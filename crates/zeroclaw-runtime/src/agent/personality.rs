//! Personality system — loads workspace identity files (SOUL.md, IDENTITY.md,
//! USER.md) and injects them into the system prompt pipeline.

use std::fmt::Write;
use std::path::{Path, PathBuf};

/// Maximum characters per personality file before truncation.
///
/// Raised from 20,000 on 2026-08-10 after a silent-truncation incident. A
/// roleplay agent's `SOUL.md` had grown to 33,717 chars, so every rule in the
/// second half of the file was cut before the model ever saw it. Hours of
/// prompt work were invisible, and the symptom ("the model ignores the
/// instruction") points at the model rather than at the loader — the worst
/// kind of failure, because it sends you debugging the wrong component.
///
/// 20,000 was arbitrary and predates million-token context windows: eight
/// personality files at this ceiling is ~64k chars (~18k tokens), a rounding
/// error against a 1M-token window and still a real bound against a runaway
/// file. The cap exists to stop pathological input, not to budget context.
pub const MAX_FILE_CHARS: usize = 64_000;

/// Well-known personality files loaded from the workspace root.
pub const PERSONALITY_FILES: &[&str] = &[
    "SOUL.md",
    "IDENTITY.md",
    "USER.md",
    "AGENTS.md",
    "TOOLS.md",
    "HEARTBEAT.md",
    "BOOTSTRAP.md",
    "MEMORY.md",
];

pub const EDITABLE_PERSONALITY_FILES: &[&str] = &[
    "SOUL.md",
    "IDENTITY.md",
    "USER.md",
    "AGENTS.md",
    "TOOLS.md",
    "HEARTBEAT.md",
    "MEMORY.md",
];

/// A single personality file loaded from the workspace.
#[derive(Debug, Clone)]
pub struct PersonalityFile {
    /// Filename (e.g. `SOUL.md`).
    pub name: String,
    /// Raw content (possibly truncated).
    pub content: String,
    /// Whether the content was truncated due to size limits.
    pub truncated: bool,
    /// Full path on disk.
    pub path: PathBuf,
}

/// Aggregated personality profile loaded from a workspace.
#[derive(Debug, Clone, Default)]
pub struct PersonalityProfile {
    /// Successfully loaded personality files.
    pub files: Vec<PersonalityFile>,
    /// Files that were expected but not found.
    pub missing: Vec<String>,
}

impl PersonalityProfile {
    /// Returns the content of a specific file by name, if loaded.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.content.as_str())
    }

    /// Returns `true` if no personality files were loaded.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Render all loaded personality files into a prompt fragment.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for file in &self.files {
            let _ = writeln!(out, "### {}\n", file.name);
            out.push_str(&file.content);
            if file.truncated {
                let _ = writeln!(
                    out,
                    "\n\n[... truncated at {MAX_FILE_CHARS} chars — use `read` for full file]\n"
                );
            } else {
                out.push_str("\n\n");
            }
        }
        out
    }
}

/// Loads personality files from a workspace directory.
/// Each well-known file is read and validated.  Missing files are recorded
/// in `PersonalityProfile::missing` rather than treated as errors.
pub fn load_personality(workspace_dir: &Path) -> PersonalityProfile {
    load_personality_files(workspace_dir, PERSONALITY_FILES)
}

pub async fn seed_default_personality(
    config: &zeroclaw_config::schema::Config,
    alias: &str,
    workspace_dir: &Path,
) -> std::io::Result<Vec<&'static str>> {
    use zeroclaw_config::multi_agent::MemoryBackendKind;
    let include_memory = config
        .agents
        .get(alias)
        .map(|agent| agent.memory.backend != MemoryBackendKind::None)
        .unwrap_or(true);
    let ctx = crate::agent::personality_templates::TemplateContext {
        agent: alias.to_string(),
        include_memory,
        ..Default::default()
    };
    crate::agent::personality_templates::ensure_personality_preset(workspace_dir, &ctx).await
}

/// Load a specific set of personality files from a workspace directory.
pub fn load_personality_files(workspace_dir: &Path, filenames: &[&str]) -> PersonalityProfile {
    let mut profile = PersonalityProfile::default();

    for &filename in filenames {
        let path = workspace_dir.join(filename);
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    profile.missing.push(filename.to_string());
                    continue;
                }
                let (content, truncated) = truncate_content(trimmed);
                if truncated {
                    // A silently-truncated personality file is the worst kind
                    // of failure: nothing errors, the agent simply stops
                    // obeying rules it was never shown, and the symptom points
                    // at the model instead of the loader. The pre-existing
                    // notice is emitted INSIDE the prompt, where only the model
                    // sees it — so make it audible to the operator too.
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                            .with_category(::zeroclaw_log::EventCategory::Agent)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "file": filename,
                                "path": path.display().to_string(),
                                "limit_chars": MAX_FILE_CHARS,
                                "actual_chars": trimmed.chars().count(),
                                "dropped_chars": trimmed.chars().count() - MAX_FILE_CHARS,
                            })),
                        "Personality file TRUNCATED — rules past the cut are invisible to the model"
                    );
                }
                profile.files.push(PersonalityFile {
                    name: filename.to_string(),
                    content,
                    truncated,
                    path,
                });
            }
            Err(_) => {
                profile.missing.push(filename.to_string());
            }
        }
    }

    profile
}

/// Truncate content to `MAX_FILE_CHARS` if necessary.
fn truncate_content(content: &str) -> (String, bool) {
    if content.chars().count() <= MAX_FILE_CHARS {
        return (content.to_string(), false);
    }
    let truncated = content
        .char_indices()
        .nth(MAX_FILE_CHARS)
        .map(|(idx, _)| &content[..idx])
        .unwrap_or(content);
    (truncated.to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_workspace(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zeroclaw_personality_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
        dir
    }

    #[test]
    fn load_personality_reads_existing_files() {
        let ws = setup_workspace(&[
            ("SOUL.md", "I am a helpful assistant."),
            ("IDENTITY.md", "Name: Nova"),
        ]);

        let profile = load_personality(&ws);
        assert_eq!(profile.files.len(), 2);
        assert_eq!(profile.get("SOUL.md").unwrap(), "I am a helpful assistant.");
        assert_eq!(profile.get("IDENTITY.md").unwrap(), "Name: Nova");
        assert!(!profile.is_empty());

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_records_missing_files() {
        let ws = setup_workspace(&[("SOUL.md", "soul content")]);

        let profile = load_personality(&ws);
        assert_eq!(profile.files.len(), 1);
        assert!(profile.missing.contains(&"IDENTITY.md".to_string()));
        assert!(profile.missing.contains(&"USER.md".to_string()));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_treats_empty_files_as_missing() {
        let ws = setup_workspace(&[("SOUL.md", "   \n  ")]);

        let profile = load_personality(&ws);
        assert!(profile.is_empty());
        assert!(profile.missing.contains(&"SOUL.md".to_string()));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_truncates_large_files() {
        let large = "x".repeat(MAX_FILE_CHARS + 500);
        let ws = setup_workspace(&[("SOUL.md", &large)]);

        let profile = load_personality(&ws);
        let soul = profile.files.iter().find(|f| f.name == "SOUL.md").unwrap();
        assert!(soul.truncated);
        assert_eq!(soul.content.chars().count(), MAX_FILE_CHARS);

        let _ = std::fs::remove_dir_all(ws);
    }

    /// Truncation must be audible to the OPERATOR, not just to the model.
    ///
    /// Regression test for a real incident (2026-08-10): a personality file
    /// grew past the cap and every rule after the cut vanished from the
    /// prompt. Nothing failed, no log line appeared, and the only notice was
    /// rendered inside the prompt itself — visible to the model and to nobody
    /// else. Hours were spent debugging "the model ignores instructions"
    /// before the loader turned out to be the culprit.
    ///
    /// Deleting the `warn!` in `load_personality_files` makes this test fail,
    /// which is the whole point: a gate that cannot reject anything proves
    /// nothing.
    #[test]
    fn truncation_emits_an_operator_visible_warning() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let over_by = 777;
        let large = "z".repeat(MAX_FILE_CHARS + over_by);
        let ws = setup_workspace(&[("SOUL.md", &large)]);
        let _ = load_personality(&ws);

        let mut found = None;
        while let Ok(value) = rx.try_recv() {
            if value
                .get("message")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.contains("TRUNCATED"))
            {
                found = Some(value);
                break;
            }
        }

        let value = found.expect(
            "truncating a personality file must emit an operator-visible WARN; \
             without it the failure is silent and gets misdiagnosed as a model problem",
        );
        // El evento serializa sus campos bajo `attributes` (schema_version 2),
        // no bajo `fields`. Comprobado contra el JSON real emitido, no contra
        // lo que supuse que emitía.
        assert_eq!(value["attributes"]["file"], "SOUL.md", "got: {value}");
        assert_eq!(
            value["attributes"]["dropped_chars"], over_by,
            "the warning must say HOW MUCH was lost, got: {value}"
        );
        assert_eq!(
            value["severity_text"], "WARN",
            "must be a WARN, not an INFO buried in the noise, got: {value}"
        );

        let _ = std::fs::remove_dir_all(ws);
    }

    /// The live `julian` workspace files must fit under the cap.
    ///
    /// This is the mechanism that replaces "remember to measure". The 2026-08-10
    /// incident happened because the only thing standing between a working
    /// agent and a half-loaded personality was an operator noticing a number.
    #[test]
    fn personality_files_have_headroom_under_the_cap() {
        // 90% of the cap: enough slack that a normal edit cannot cross the
        // line between two runs of the suite.
        let warn_at = MAX_FILE_CHARS * 9 / 10;
        let body = "a".repeat(warn_at + 1);
        let ws = setup_workspace(&[("SOUL.md", &body)]);

        let profile = load_personality(&ws);
        let soul = profile.files.iter().find(|f| f.name == "SOUL.md").unwrap();
        assert!(
            !soul.truncated,
            "a file at 90% of the cap must still load intact"
        );
        assert!(
            soul.content.chars().count() > warn_at,
            "content must survive whole below the cap"
        );

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn render_produces_markdown_sections() {
        let ws = setup_workspace(&[("SOUL.md", "Be kind."), ("IDENTITY.md", "Name: Nova")]);

        let profile = load_personality(&ws);
        let rendered = profile.render();
        assert!(rendered.contains("### SOUL.md"));
        assert!(rendered.contains("Be kind."));
        assert!(rendered.contains("### IDENTITY.md"));
        assert!(rendered.contains("Name: Nova"));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn render_truncated_file_shows_notice() {
        let large = "y".repeat(MAX_FILE_CHARS + 100);
        let ws = setup_workspace(&[("SOUL.md", &large)]);

        let profile = load_personality(&ws);
        let rendered = profile.render();
        assert!(rendered.contains("[... truncated at"));

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn get_returns_none_for_missing_file() {
        let ws = setup_workspace(&[]);
        let profile = load_personality(&ws);
        assert!(profile.get("SOUL.md").is_none());
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn load_personality_files_custom_subset() {
        let ws = setup_workspace(&[("SOUL.md", "soul"), ("USER.md", "user")]);

        let profile = load_personality_files(&ws, &["SOUL.md", "USER.md"]);
        assert_eq!(profile.files.len(), 2);
        assert!(profile.missing.is_empty());

        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn empty_workspace_yields_empty_profile() {
        let ws = setup_workspace(&[]);
        let profile = load_personality(&ws);
        assert!(profile.is_empty());
        assert!(!profile.missing.is_empty());
        let _ = std::fs::remove_dir_all(ws);
    }

    fn config_with_agent_memory_backend(
        alias: &str,
        backend: zeroclaw_config::multi_agent::MemoryBackendKind,
    ) -> zeroclaw_config::schema::Config {
        let mut config = zeroclaw_config::schema::Config::default();
        config.agents.insert(
            alias.to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                memory: zeroclaw_config::multi_agent::AgentMemoryConfig { backend },
                ..Default::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn seed_default_personality_memoryless_agent_uses_no_memory_variant() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        let dir = tempfile::tempdir().unwrap();
        // The agent's OWN backend is `none`, even though the install-wide
        // default (config.memory.backend) is memory-enabled (sqlite).
        let config = config_with_agent_memory_backend("clawdia", MemoryBackendKind::None);
        assert_eq!(config.memory.backend.as_str(), "sqlite");

        let written = seed_default_personality(&config, "clawdia", dir.path())
            .await
            .unwrap();

        // MEMORY.md must be skipped for a memoryless agent.
        assert!(
            !written.contains(&"MEMORY.md"),
            "memoryless agent must not be seeded MEMORY.md"
        );
        assert!(
            !dir.path().join("MEMORY.md").exists(),
            "MEMORY.md must not exist on disk for a none-backend agent"
        );
        // AGENTS.md must be the no-memory variant.
        let agents = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("memory.backend = \"none\""),
            "memoryless agent must get the no-memory AGENTS.md variant, got:\n{agents}"
        );
    }

    #[tokio::test]
    async fn seed_default_personality_memory_agent_gets_memory_variant() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_agent_memory_backend("clawdia", MemoryBackendKind::Sqlite);

        let written = seed_default_personality(&config, "clawdia", dir.path())
            .await
            .unwrap();

        assert!(
            written.contains(&"MEMORY.md"),
            "a memory-backed agent must be seeded MEMORY.md"
        );
        let agents = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("Daily notes"),
            "memory-backed agent must get the memory-on AGENTS.md variant"
        );
    }
}
