use crate::{
    errors::{SkillsError, SkillsResult},
    models::{SkillEntry, SkillsConfig},
    providers::{ExtractTarget, ProviderRegistry, SkillProvider},
    utils::{calculate_checksum, ensure_skill_manifest},
};
use std::{collections::HashSet, fs, path::Path};

use super::prompt::confirm_action;

struct PendingSkill {
    name: String,
    path: String,
    sha: String,
}

struct DownloadBatch<'a> {
    provider_idx: usize,
    provider: &'a dyn SkillProvider,
    archive_url: String,
    skills: Vec<PendingSkill>,
}

pub fn sync_skills(base_dir: &Path, registry: &ProviderRegistry) -> SkillsResult<()> {
    let config_path = base_dir.join("skills.toml");
    let mut config = SkillsConfig::from_file(&config_path)?;

    let skills_dir = base_dir.join("skills");

    if config.skills.is_empty() {
        println!("No skills configured in skills.toml");
        return Ok(());
    }

    let mut batches: Vec<DownloadBatch<'_>> = Vec::new();

    for (name, entry) in &config.skills {
        if !needs_download(name, entry, &skills_dir) {
            continue;
        }

        let Ok((provider_idx, provider)) = registry.get_indexed(&entry.source_url) else {
            eprintln!("[{}] No provider available for: {}", name, entry.source_url);
            continue;
        };

        let archive_url = provider.archive_url_for_entry(entry);
        let pending = PendingSkill {
            name: name.clone(),
            path: entry.path.clone(),
            sha: entry.sha.clone(),
        };

        // `fetch_and_extract` matches each archive entry against the first
        // target whose path prefix matches, so overlapping paths cannot share
        // a single extraction pass.
        if let Some(batch) = batches.iter_mut().find(|batch| {
            batch.provider_idx == provider_idx
                && batch.archive_url == archive_url
                && !batch
                    .skills
                    .iter()
                    .any(|existing| paths_overlap(&existing.path, &pending.path))
        }) {
            batch.skills.push(pending);
        } else {
            batches.push(DownloadBatch {
                provider_idx,
                provider,
                archive_url,
                skills: vec![pending],
            });
        }
    }

    let temp_root = skills_dir.join(".sync.tmp");

    for batch in batches {
        let label = batch
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        println!("[{}] Downloading...", label);

        if temp_root.exists() {
            fs::remove_dir_all(&temp_root).ok();
        }
        if let Err(e) = fs::create_dir_all(&temp_root) {
            eprintln!("[{}] Failed to create temp directory: {}", label, e);
            continue;
        }

        let targets: Vec<_> = batch
            .skills
            .iter()
            .map(|skill| ExtractTarget {
                path: skill.path.clone(),
                dest_dir: temp_root.join(&skill.name),
            })
            .collect();

        let missing_paths: HashSet<String> = match batch
            .provider
            .fetch_and_extract(&batch.archive_url, &targets)
        {
            Ok(()) => HashSet::new(),
            Err(SkillsError::PathNotFound(paths)) => paths.into_iter().collect(),
            Err(e) => {
                eprintln!("[{}] Download failed: {}", label, e);
                fs::remove_dir_all(&temp_root).ok();
                continue;
            }
        };

        for skill in &batch.skills {
            if missing_paths.contains(&skill.path) {
                eprintln!(
                    "[{}] Download failed: {}",
                    skill.name,
                    SkillsError::PathNotFound(vec![skill.path.clone()])
                );
                continue;
            }
            finalize_synced_skill(skill, &mut config, &skills_dir, &temp_root);
        }

        fs::remove_dir_all(&temp_root).ok();
    }

    config.save(&config_path)?;

    Ok(())
}

fn needs_download(name: &str, entry: &SkillEntry, skills_dir: &Path) -> bool {
    let skill_dir = skills_dir.join(name);
    if !skill_dir.exists() {
        return true;
    }

    match calculate_checksum(&skill_dir) {
        Ok(checksum) if checksum == entry.checksum => {
            println!(
                "[{}] Up to date ({})",
                name,
                &entry.sha[..7.min(entry.sha.len())]
            );
            false
        }
        Ok(_) => {
            println!(
                "[{}] Checksum mismatch - local modifications detected",
                name
            );

            confirm_action("Overwrite local changes?")
        }
        Err(e) => {
            eprintln!("[{}] Error calculating checksum: {}", name, e);
            true
        }
    }
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let a = a.trim_matches('/');
    let b = b.trim_matches('/');
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

fn finalize_synced_skill(
    skill: &PendingSkill,
    config: &mut SkillsConfig,
    skills_dir: &Path,
    temp_root: &Path,
) {
    let temp_dir = temp_root.join(&skill.name);
    let skill_dir = skills_dir.join(&skill.name);

    if let Err(e) = ensure_skill_manifest(&temp_dir) {
        eprintln!("[{}] Downloaded but invalid skill: {}", skill.name, e);
        return;
    }

    if skill_dir.exists() {
        fs::remove_dir_all(&skill_dir).ok();
    }

    if let Err(e) = fs::rename(&temp_dir, &skill_dir) {
        eprintln!("[{}] Failed to move to final location: {}", skill.name, e);
        return;
    }

    match calculate_checksum(&skill_dir) {
        Ok(checksum) => {
            if let Some(entry) = config.skills.get_mut(&skill.name) {
                entry.checksum = checksum;
            }
            println!(
                "[{}] Downloaded ({}) → {}",
                skill.name,
                &skill.sha[..7.min(skill.sha.len())],
                skill_dir.display()
            );
        }
        Err(e) => {
            eprintln!(
                "[{}] Downloaded but failed to calculate checksum: {}",
                skill.name, e,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::InstallPlan;
    use std::sync::{Arc, Mutex};

    type FetchLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    struct RecordingProvider {
        url_prefix: String,
        calls: FetchLog,
        handler: fn(&str, &[ExtractTarget]) -> SkillsResult<()>,
    }

    impl SkillProvider for RecordingProvider {
        fn handles(&self, url: &str) -> bool {
            url.starts_with(&self.url_prefix)
        }

        fn resolve_install_plan(&self, _url: &str) -> SkillsResult<InstallPlan> {
            unimplemented!("not exercised in sync tests")
        }

        fn fetch_and_extract(
            &self,
            archive_url: &str,
            targets: &[ExtractTarget],
        ) -> SkillsResult<()> {
            let paths = targets.iter().map(|t| t.path.clone()).collect();
            self.calls
                .lock()
                .unwrap()
                .push((archive_url.to_string(), paths));
            (self.handler)(archive_url, targets)
        }

        fn archive_url_for_entry(&self, entry: &SkillEntry) -> String {
            format!("archive://{}@{}", entry.slug, entry.sha)
        }
    }

    fn write_valid_skills(_archive_url: &str, targets: &[ExtractTarget]) -> SkillsResult<()> {
        for target in targets {
            fs::create_dir_all(&target.dest_dir)?;
            fs::write(
                target.dest_dir.join("SKILL.md"),
                format!("# {}", target.path),
            )?;
        }
        Ok(())
    }

    fn skill_entry(slug: &str, sha: &str, path: &str, checksum: &str) -> SkillEntry {
        SkillEntry {
            source_url: format!("https://github.com/{slug}/tree/main/{path}"),
            collection_url: None,
            slug: slug.to_string(),
            path: path.to_string(),
            sha: sha.to_string(),
            checksum: checksum.to_string(),
        }
    }

    #[test]
    fn test_sync_groups_skills_with_same_archive_url() {
        let base_dir = std::env::temp_dir().join("skills_test_sync_groups_same_archive");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "commit-please".to_string(),
            skill_entry("owner/a", "6d33bc6", "skills/commit-please", "sha256:old"),
        );
        config.skills.insert(
            "engineer-design".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-design",
                "sha256:old",
            ),
        );
        config.skills.insert(
            "engineer-implement".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-implement",
                "sha256:old",
            ),
        );
        config.skills.insert(
            "engineer-requirement".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-requirement",
                "sha256:old",
            ),
        );
        config.skills.insert(
            "engineer-review".to_string(),
            skill_entry(
                "owner/eng",
                "a0122ad",
                "skills/engineer-review",
                "sha256:old",
            ),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: write_valid_skills,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        let recorded = calls.lock().unwrap();
        assert_eq!(
            *recorded,
            vec![
                (
                    "archive://owner/a@6d33bc6".to_string(),
                    vec!["skills/commit-please".to_string()],
                ),
                (
                    "archive://owner/eng@d522991".to_string(),
                    vec![
                        "skills/engineer-design".to_string(),
                        "skills/engineer-implement".to_string(),
                        "skills/engineer-requirement".to_string(),
                    ],
                ),
                (
                    "archive://owner/eng@a0122ad".to_string(),
                    vec!["skills/engineer-review".to_string()],
                ),
            ]
        );

        let reloaded = SkillsConfig::from_file(base_dir.join("skills.toml")).unwrap();
        for name in [
            "commit-please",
            "engineer-design",
            "engineer-implement",
            "engineer-requirement",
            "engineer-review",
        ] {
            let dir = base_dir.join("skills").join(name);
            assert!(dir.join("SKILL.md").exists());
            assert_eq!(
                reloaded.skills[name].checksum,
                calculate_checksum(&dir).unwrap()
            );
        }
        assert!(!base_dir.join("skills/.sync.tmp").exists());

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_skips_up_to_date_skills_when_batching() {
        let base_dir = std::env::temp_dir().join("skills_test_sync_skips_up_to_date");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        let existing_dir = base_dir.join("skills/engineer-design");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join("SKILL.md"), b"# existing").unwrap();
        let existing_checksum = calculate_checksum(&existing_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "engineer-design".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-design",
                &existing_checksum,
            ),
        );
        config.skills.insert(
            "engineer-implement".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-implement",
                "sha256:old",
            ),
        );
        config.skills.insert(
            "engineer-requirement".to_string(),
            skill_entry(
                "owner/eng",
                "d522991",
                "skills/engineer-requirement",
                "sha256:old",
            ),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: write_valid_skills,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        let recorded = calls.lock().unwrap();
        assert_eq!(
            *recorded,
            vec![(
                "archive://owner/eng@d522991".to_string(),
                vec![
                    "skills/engineer-implement".to_string(),
                    "skills/engineer-requirement".to_string(),
                ],
            )]
        );
        assert_eq!(
            fs::read_to_string(existing_dir.join("SKILL.md")).unwrap(),
            "# existing"
        );

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_continues_after_batch_failure_and_cleans_temp() {
        fn fail_first_repo(archive_url: &str, targets: &[ExtractTarget]) -> SkillsResult<()> {
            if archive_url.contains("owner/bad") {
                return Err(SkillsError::NetworkError("boom".to_string()));
            }
            write_valid_skills(archive_url, targets)
        }

        let base_dir = std::env::temp_dir().join("skills_test_sync_continues_after_failure");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "a-bad-1".to_string(),
            skill_entry("owner/bad", "1111111", "skills/bad-1", "sha256:old"),
        );
        config.skills.insert(
            "a-bad-2".to_string(),
            skill_entry("owner/bad", "1111111", "skills/bad-2", "sha256:old"),
        );
        config.skills.insert(
            "b-good".to_string(),
            skill_entry("owner/good", "2222222", "skills/good", "sha256:old"),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: fail_first_repo,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        assert!(!base_dir.join("skills/a-bad-1").exists());
        assert!(!base_dir.join("skills/a-bad-2").exists());
        assert!(base_dir.join("skills/b-good/SKILL.md").exists());
        assert!(!base_dir.join("skills/.sync.tmp").exists());

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_invalid_skill_does_not_block_siblings_in_same_batch() {
        fn omit_manifest_for_broken(
            _archive_url: &str,
            targets: &[ExtractTarget],
        ) -> SkillsResult<()> {
            for target in targets {
                fs::create_dir_all(&target.dest_dir)?;
                if target.path.ends_with("broken") {
                    fs::write(target.dest_dir.join("README.md"), b"no manifest")?;
                } else {
                    fs::write(target.dest_dir.join("SKILL.md"), b"# valid")?;
                }
            }
            Ok(())
        }

        let base_dir = std::env::temp_dir().join("skills_test_sync_partial_invalid");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "broken".to_string(),
            skill_entry("owner/eng", "d522991", "skills/broken", "sha256:old"),
        );
        config.skills.insert(
            "valid".to_string(),
            skill_entry("owner/eng", "d522991", "skills/valid", "sha256:old"),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: omit_manifest_for_broken,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(!base_dir.join("skills/broken").exists());
        assert!(base_dir.join("skills/valid/SKILL.md").exists());
        assert!(!base_dir.join("skills/.sync.tmp").exists());

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_separates_overlapping_paths_with_same_archive_url() {
        let base_dir = std::env::temp_dir().join("skills_test_sync_overlapping_paths");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "copy-a".to_string(),
            skill_entry("owner/eng", "d522991", "skills/shared", "sha256:old"),
        );
        config.skills.insert(
            "copy-b".to_string(),
            skill_entry("owner/eng", "d522991", "skills/shared", "sha256:old"),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: write_valid_skills,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(base_dir.join("skills/copy-a/SKILL.md").exists());
        assert!(base_dir.join("skills/copy-b/SKILL.md").exists());

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_partial_path_not_found_still_syncs_siblings() {
        fn extract_found_then_report_missing(
            _archive_url: &str,
            targets: &[ExtractTarget],
        ) -> SkillsResult<()> {
            let mut missing = Vec::new();
            for target in targets {
                if target.path.ends_with("missing") {
                    missing.push(target.path.clone());
                } else {
                    fs::create_dir_all(&target.dest_dir)?;
                    fs::write(target.dest_dir.join("SKILL.md"), b"# valid")?;
                }
            }
            if !missing.is_empty() {
                return Err(SkillsError::PathNotFound(missing));
            }
            Ok(())
        }

        let base_dir = std::env::temp_dir().join("skills_test_sync_partial_path_not_found");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "missing".to_string(),
            skill_entry("owner/eng", "d522991", "skills/missing", "sha256:old"),
        );
        config.skills.insert(
            "valid".to_string(),
            skill_entry("owner/eng", "d522991", "skills/valid", "sha256:old"),
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let calls: FetchLog = Arc::new(Mutex::new(Vec::new()));
        let registry = ProviderRegistry::new(vec![Box::new(RecordingProvider {
            url_prefix: "https://github.com/".to_string(),
            calls: Arc::clone(&calls),
            handler: extract_found_then_report_missing,
        })]);

        sync_skills(&base_dir, &registry).unwrap();

        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(!base_dir.join("skills/missing").exists());
        let valid_dir = base_dir.join("skills/valid");
        assert!(valid_dir.join("SKILL.md").exists());
        assert!(!base_dir.join("skills/.sync.tmp").exists());

        let reloaded = SkillsConfig::from_file(base_dir.join("skills.toml")).unwrap();
        assert_eq!(reloaded.skills["missing"].checksum, "sha256:old");
        assert_eq!(
            reloaded.skills["valid"].checksum,
            calculate_checksum(&valid_dir).unwrap()
        );

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_sync_separates_distinct_zst_providers_with_same_archive_url() {
        struct ZstProviderA;
        struct ZstProviderB;

        impl SkillProvider for ZstProviderA {
            fn handles(&self, url: &str) -> bool {
                url.starts_with("https://provider-a.example/")
            }
            fn resolve_install_plan(&self, _url: &str) -> SkillsResult<InstallPlan> {
                unimplemented!()
            }
            fn fetch_and_extract(
                &self,
                _archive_url: &str,
                targets: &[ExtractTarget],
            ) -> SkillsResult<()> {
                assert_eq!(targets.len(), 1);
                fs::create_dir_all(&targets[0].dest_dir)?;
                fs::write(targets[0].dest_dir.join("SKILL.md"), b"# from A")?;
                Ok(())
            }
            fn archive_url_for_entry(&self, _entry: &SkillEntry) -> String {
                "archive://same".to_string()
            }
        }

        impl SkillProvider for ZstProviderB {
            fn handles(&self, url: &str) -> bool {
                url.starts_with("https://provider-b.example/")
            }
            fn resolve_install_plan(&self, _url: &str) -> SkillsResult<InstallPlan> {
                unimplemented!()
            }
            fn fetch_and_extract(
                &self,
                _archive_url: &str,
                targets: &[ExtractTarget],
            ) -> SkillsResult<()> {
                assert_eq!(targets.len(), 1);
                fs::create_dir_all(&targets[0].dest_dir)?;
                fs::write(targets[0].dest_dir.join("SKILL.md"), b"# from B")?;
                Ok(())
            }
            fn archive_url_for_entry(&self, _entry: &SkillEntry) -> String {
                "archive://same".to_string()
            }
        }

        let base_dir = std::env::temp_dir().join("skills_test_sync_zst_providers");
        if base_dir.exists() {
            fs::remove_dir_all(&base_dir).unwrap();
        }
        fs::create_dir_all(&base_dir).unwrap();

        let mut config = SkillsConfig::default();
        config.skills.insert(
            "skill-a".to_string(),
            SkillEntry {
                source_url: "https://provider-a.example/repo/tree/main/skills/a".to_string(),
                collection_url: None,
                slug: "owner/repo".to_string(),
                path: "skills/a".to_string(),
                sha: "1111111".to_string(),
                checksum: "sha256:old".to_string(),
            },
        );
        config.skills.insert(
            "skill-b".to_string(),
            SkillEntry {
                source_url: "https://provider-b.example/repo/tree/main/skills/b".to_string(),
                collection_url: None,
                slug: "owner/repo".to_string(),
                path: "skills/b".to_string(),
                sha: "1111111".to_string(),
                checksum: "sha256:old".to_string(),
            },
        );
        config.save(base_dir.join("skills.toml")).unwrap();

        let registry = ProviderRegistry::new(vec![Box::new(ZstProviderA), Box::new(ZstProviderB)]);
        sync_skills(&base_dir, &registry).unwrap();

        assert_eq!(
            fs::read_to_string(base_dir.join("skills/skill-a/SKILL.md")).unwrap(),
            "# from A"
        );
        assert_eq!(
            fs::read_to_string(base_dir.join("skills/skill-b/SKILL.md")).unwrap(),
            "# from B"
        );

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn test_paths_overlap() {
        assert!(paths_overlap("skills/a", "skills/a"));
        assert!(paths_overlap("skills/a/", "skills/a"));
        assert!(paths_overlap("skills/a", "skills/a/sub"));
        assert!(paths_overlap("skills/a/sub", "skills/a"));
        assert!(!paths_overlap("skills/a", "skills/ab"));
        assert!(!paths_overlap("skills/a", "skills/b"));
    }
}
