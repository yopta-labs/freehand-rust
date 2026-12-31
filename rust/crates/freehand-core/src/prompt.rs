use crate::config::{find_git_root, freehand_home, UserConfig};
use std::fs;
use std::path::{Path, PathBuf};

pub const BASE_PROMPT_TEMPLATE: &str = include_str!("../../../../assets/prompt.md");

pub const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";

pub const DISPLAY_NOTE: &str = "\n## Displaying images\nTo show an image or chart you created to the person in the interface, link to its local path in your reply with standard Markdown: `![description](path/to/image.png)`.\n";

pub const PROGRESS_NOTE: &str = "\n## Progress updates\nWhen a task takes several commands, include a brief one-sentence progress update alongside tool calls every few steps so the person knows what you are doing.\n";

pub fn image_part_for_provider(provider: &str) -> &'static str {
    match provider {
        "openai-responses" => "an input_image part",
        "anthropic" => "an image block",
        _ => "an image_url part",
    }
}

pub fn compose_session_prompt_file(interactive: bool, web: bool) -> String {
    let mut s = BASE_PROMPT_TEMPLATE.to_string();
    if !s.ends_with('\n') {
        s.push('\n');
    }
    if web {
        s.push_str(DISPLAY_NOTE);
    }
    if interactive {
        s.push_str(INTERACTIVE_NOTE);
    }
    s
}

pub fn render_runtime_prompt(
    session_dir: &Path,
    provider: &str,
    progress_updates: bool,
    questions: bool,
) -> String {
    let prompt_file = session_dir.join("prompt.md");
    let template =
        fs::read_to_string(&prompt_file).unwrap_or_else(|_| BASE_PROMPT_TEMPLATE.to_string());
    // Match the built-in declaration only. Do not rewrite examples or user-edited instructions.
    let template = if questions {
        template.replacen("\nTool: bash.\n", "\nTools: bash, request_user_input.\n", 1)
    } else {
        template
    };
    let transcript_path = session_dir.join("transcript.json");
    let mut rendered = template
        .replace("{transcript_path}", &transcript_path.to_string_lossy())
        .replace("{image_part}", image_part_for_provider(provider));
    if progress_updates {
        rendered.push_str(PROGRESS_NOTE);
    }
    rendered
}

const MAX_INSTRUCTION_CHARS: usize = 40_000;

fn truncate_instructions(raw: &str, path: &Path) -> String {
    if raw.chars().count() <= MAX_INSTRUCTION_CHARS {
        raw.trim().to_string()
    } else {
        let head: String = raw.chars().take(MAX_INSTRUCTION_CHARS).collect();
        format!(
            "{}\n…[truncated; full file: {}]",
            head.trim_end(),
            path.display()
        )
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub model_invocation: bool,
    pub source: &'static str,
}

pub fn skill_directories(cwd: &Path, include_project: bool) -> Vec<(PathBuf, &'static str)> {
    let profile = freehand_home();
    let home = dirs::home_dir();
    let mut roots = Vec::new();
    if let Some(home) = home.as_ref().filter(|h| h.join(".freehand") == profile) {
        roots.push((home.join(".agents/skills"), "shared"));
    }
    roots.push((profile.join("skills"), "freehand"));
    if include_project {
        let canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
        let home = home.and_then(|h| fs::canonicalize(h).ok());
        let mut bases = vec![
            find_git_root(&canon).unwrap_or_else(|| canon.clone()),
            canon,
        ];
        bases.dedup();
        for base in bases {
            // Trusting $HOME must not reintroduce a different profile's personal skills.
            if Some(&base) == home.as_ref() {
                continue;
            }
            for dir in [".agents/skills", ".freehand/skills"] {
                roots.push((base.join(dir), "project"));
            }
        }
    }
    roots
}

pub fn discover_skills(cwd: &Path, include_project: bool) -> Vec<DiscoveredSkill> {
    use std::io::Read;
    const HEADER_LIMIT: u64 = 64 * 1024;
    let mut skills = std::collections::BTreeMap::new();
    for (root, source) in skill_directories(cwd, include_project) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for folder in entries {
            let path = folder.join("SKILL.md");
            if !path.is_file() {
                continue;
            }
            let Ok(file) = fs::File::open(&path) else {
                continue;
            };
            let mut bytes = Vec::new();
            if file.take(HEADER_LIMIT).read_to_end(&mut bytes).is_err() {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let (name, description, model_invocation) =
                parse_skill_frontmatter(text.trim_start_matches('\u{feff}'), &folder);
            // Later roots take precedence both in slash completion and in the skills index.
            skills.insert(
                name.to_lowercase(),
                DiscoveredSkill {
                    name,
                    description: description.chars().take(500).collect(),
                    path,
                    model_invocation,
                    source,
                },
            );
        }
    }
    skills.into_values().collect()
}

fn parse_skill_frontmatter(text: &str, dir: &Path) -> (String, String, bool) {
    let fallback_name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".into());
    let mut name = fallback_name;
    let mut desc = String::new();
    let mut model_inv = true;

    if let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    {
        // An incomplete header could still disable automatic invocation beyond the scan limit.
        model_inv = false;
        if let Some(end) = rest.find("\n---") {
            model_inv = true;
            let header = &rest[..end];
            for line in header.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    match k {
                        "name" if !v.is_empty() => name = v.to_string(),
                        "description" => desc = v.to_string(),
                        "disable-model-invocation" => {
                            let lv = v.to_lowercase();
                            if lv == "true" || lv == "yes" || lv == "1" {
                                model_inv = false;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    (name, desc, model_inv)
}

pub fn build_context_block(cwd: &Path, project_trusted: bool, user_cfg: &UserConfig) -> String {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let git_root = find_git_root(&canon_cwd);
    let shell_env = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
    let shell_base = Path::new(&shell_env)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "sh".into());
    let os_desc = detect_os_string();
    let date_str = chrono::Local::now().format("%Y-%m-%d").to_string();

    let mut sections = Vec::new();
    let mut env_lines = vec![
        "<environment>".to_string(),
        format!("cwd: {}", canon_cwd.display()),
        format!("os: {os_desc}"),
        format!("shell: {shell_base} (commands run in bash -lc)"),
        format!("date: {date_str}"),
    ];
    if let Some(gr) = &git_root {
        env_lines.push(format!("git repository: {}", gr.display()));
    }
    env_lines.push("</environment>".to_string());
    sections.push(env_lines.join("\n"));

    // Global ~/.freehand/AGENTS.md
    let global_agents = freehand_home().join("AGENTS.md");
    if let Ok(raw) = fs::read_to_string(&global_agents) {
        if !raw.trim().is_empty() {
            sections.push(format!(
                "<user_instructions path=\"{}\">\n{}\n</user_instructions>",
                global_agents.display(),
                truncate_instructions(&raw, &global_agents)
            ));
        }
    }

    // Trusted project AGENTS.md / CLAUDE.md chain from git_root -> cwd
    if project_trusted {
        let top = git_root.clone().unwrap_or_else(|| canon_cwd.clone());
        let mut chain = Vec::new();
        let mut cur = canon_cwd.as_path();
        loop {
            chain.push(cur.to_path_buf());
            if cur == top.as_path() {
                break;
            }
            match cur.parent() {
                Some(p) => cur = p,
                None => break,
            }
        }
        chain.reverse();

        let fallbacks = user_cfg
            .instruction_fallbacks
            .clone()
            .unwrap_or_else(|| vec!["CLAUDE.md".into()]);
        let mut candidates = vec!["AGENTS.md".to_string()];
        candidates.extend(fallbacks);

        for dir in chain {
            for fname in &candidates {
                let fpath = dir.join(fname);
                if let Ok(raw) = fs::read_to_string(&fpath) {
                    if !raw.trim().is_empty() {
                        sections.push(format!(
                            "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                            fpath.display(),
                            truncate_instructions(&raw, &fpath)
                        ));
                        break;
                    }
                }
            }
        }
    }

    // Discovered skills
    let skills: Vec<_> = discover_skills(&canon_cwd, project_trusted)
        .into_iter()
        .filter(|s| s.model_invocation)
        .collect();
    if !skills.is_empty() {
        let mut lines = vec![
            "<skills>".to_string(),
            "Instructions the person keeps for particular kinds of task, one file each. Read a file when your task matches its description.".to_string(),
        ];
        for sk in skills {
            lines.push(format!(
                "- {}: {} ({})",
                sk.name,
                sk.description,
                sk.path.display()
            ));
        }
        lines.push("</skills>".to_string());
        sections.push(lines.join("\n"));
    }

    // MCP servers
    if !user_cfg.mcp_servers.is_empty() {
        let mut lines = vec![
            "<mcp_servers>".to_string(),
            "Configured MCP servers accessible via `freehand mcp tools <server>` and `freehand mcp call <server> <tool> '<JSON>'`:".to_string(),
        ];
        for name in user_cfg.mcp_servers.keys() {
            lines.push(format!("- {name}"));
        }
        lines.push("</mcp_servers>".to_string());
        sections.push(lines.join("\n"));
    }

    format!("<context>\n{}\n</context>\n\n", sections.join("\n\n"))
}

fn detect_os_string() -> String {
    let arch = std::env::consts::ARCH;
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    format!("{os} ({arch})")
}
