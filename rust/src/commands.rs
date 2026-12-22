//! Discovery for skills and slash commands. Personal and trusted project files are searched
//! separately so entering a directory does not make all of its instructions available by default.

use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub model_invocation: bool,
}

const BUILTINS: &[(&str, &str, &str)] = &[
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: \
         how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and \
         the conventions and rules that matter here. Keep it short and specific to this repository. If there \
         is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful \
         reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most \
         important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    let path = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn bases(cwd: &Path, project: bool) -> Vec<PathBuf> {
    if !project {
        return Vec::new();
    }
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let mut dirs = Vec::new();
    if let Some(root) = git_root(&cwd).filter(|root| root != &cwd) {
        dirs.push(root);
    }
    dirs.push(cwd);
    dirs
}

pub fn skill_dirs(home: &Path, cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![home.join("skills")];
    for base in bases(cwd, project) {
        dirs.extend([base.join(".agents/skills"), base.join(".freehand/skills")]);
    }
    dirs
}

fn entries(root: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort_unstable();
    entries
}

fn prefix(path: &Path, limit: u64) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn split_front_matter(text: &str) -> (&str, &str) {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or_default();
    if first.trim() == "---" {
        let mut offset = first.len();
        for line in lines {
            if line.trim() == "---" {
                return (&text[first.len()..offset], &text[offset + line.len()..]);
            }
            offset += line.len();
        }
    }
    ("", text)
}

fn front_matter(text: &str) -> BTreeMap<&str, String> {
    let (meta, _) = split_front_matter(text);
    let mut fields = BTreeMap::<&str, String>::new();
    let mut previous = None;
    for line in meta.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(value) = previous.and_then(|key| fields.get_mut(key)) {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(line.trim());
                continue;
            }
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if key.is_empty() || key.starts_with('#') {
                continue;
            }
            let value = value.trim();
            let value = if matches!(value, ">" | "|" | ">-" | "|-") {
                ""
            } else {
                value.trim_matches(['\'', '"'])
            };
            fields.insert(key, value.to_owned());
            previous = Some(key);
        }
    }
    fields
}

fn description(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

pub fn skills(home: &Path, cwd: &Path, project: bool) -> Vec<Skill> {
    let mut found = BTreeMap::new();
    for root in skill_dirs(home, cwd, project) {
        for dir in entries(&root) {
            let path = dir.join("SKILL.md");
            let Some(text) = prefix(&path, 32_000) else {
                continue;
            };
            let meta = front_matter(&text);
            let name = meta
                .get("name")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    dir.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            let desc = meta.get("description").map_or("", String::as_str);
            let disabled = meta.get("disable-model-invocation").is_some_and(|s| {
                matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1")
            });
            found.insert(
                name.clone(),
                Skill {
                    name,
                    description: description(desc, 500),
                    path,
                    model_invocation: !disabled,
                },
            );
        }
    }
    found.into_values().collect()
}

pub struct Slash {
    pub description: String,
    body: Body,
}

enum Body {
    Builtin(&'static str),
    Skill(PathBuf),
    File(PathBuf),
}

fn valid(name: &str) -> bool {
    name.len() <= 40
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

pub fn available(home: &Path, cwd: &Path, project: bool) -> BTreeMap<String, Slash> {
    let mut found = BTreeMap::new();
    for &(name, about, body) in BUILTINS {
        found.insert(
            name.to_owned(),
            Slash {
                description: about.into(),
                body: Body::Builtin(body),
            },
        );
    }
    for skill in skills(home, cwd, project) {
        let name = skill.name.to_ascii_lowercase();
        if valid(&name) {
            let about = if skill.description.is_empty() {
                "a skill"
            } else {
                &skill.description
            };
            found.insert(
                name,
                Slash {
                    description: format!("{} (skill)", description(about, 200)),
                    body: Body::Skill(skill.path),
                },
            );
        }
    }
    let mut dirs = vec![home.join("commands")];
    dirs.extend(
        bases(cwd, project)
            .into_iter()
            .map(|base| base.join(".freehand/commands")),
    );
    for dir in dirs {
        for path in entries(&dir) {
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if !valid(&name) {
                continue;
            }
            let Some(text) = prefix(&path, 80_000) else {
                continue;
            };
            let text: String = text.chars().take(20_000).collect();
            let meta = front_matter(&text);
            let about = meta
                .get("description")
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || {
                        split_front_matter(&text)
                            .1
                            .lines()
                            .map(str::trim)
                            .find(|s| !s.is_empty())
                            .unwrap_or_default()
                            .trim_start_matches('#')
                    },
                    String::as_str,
                );
            found.insert(
                name,
                Slash {
                    description: description(about, 200),
                    body: Body::File(path),
                },
            );
        }
    }
    for name in [
        "help",
        "exit",
        "quit",
        "retry",
        "skills",
        "diff",
        "undo",
        "auto-reset",
        "next",
        "copy",
        "fork",
        "context",
        "thinking",
        "export",
        "rewind",
        "new",
        "resume",
        "rename",
        "status",
        "model",
        "effort",
        "usage",
        "connection",
        "login",
        "logout",
        "mcp",
        "theme",
        "vim",
        "mouse",
    ] {
        found.remove(name);
    }
    found
}

pub fn expand(home: &Path, cwd: &Path, project: bool, text: &str) -> Option<String> {
    let text = text.trim().strip_prefix('/')?;
    let (head, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let name = head.to_ascii_lowercase();
    if !valid(&name) {
        return None;
    }
    let args = args.trim();
    let body = match available(home, cwd, project).remove(&name)?.body {
        Body::Builtin(body) => body.to_owned(),
        Body::Skill(path) => format!(
            "Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS",
            path.display()
        ),
        Body::File(path) if path.is_file() => {
            split_front_matter(&String::from_utf8_lossy(&fs::read(path).ok()?))
                .1
                .to_owned()
        }
        Body::File(_) => return None,
    };
    let expanded = if body.contains("$ARGUMENTS") {
        body.replace("$ARGUMENTS", args)
    } else if !args.is_empty() {
        format!("{}\n\n{args}", body.trim_end())
    } else {
        body
    };
    (!expanded.trim().is_empty()).then(|| expanded.trim().to_owned())
}

impl Slash {
    pub fn is_skill(&self) -> bool {
        matches!(self.body, Body::Skill(_))
    }
}

// Completion and submission must agree even for an unfinished code example.
pub fn inline_skills(text: &str) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut ticks = 0;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if let Some((marker, width)) = fence {
            if trimmed.len() >= width && trimmed.chars().all(|c| c == marker) {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
            let width = trimmed.chars().take_while(|c| *c == marker).count();
            if width >= 3 {
                fence = Some((marker, width));
                ticks = 0;
                continue;
            }
        }
        let mut chars = line.char_indices().peekable();
        let mut boundary = true;
        while let Some((i, c)) = chars.next() {
            if c == '`' {
                let mut width = 1;
                while chars.next_if(|(_, ch)| *ch == '`').is_some() {
                    width += 1;
                }
                if ticks == 0 {
                    ticks = width;
                } else if width == ticks {
                    ticks = 0;
                }
            } else if c == '/' && ticks == 0 && boundary {
                let word = line[i + 1..]
                    .split(|ch: char| !ch.is_alphanumeric() && !"_-./".contains(ch))
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if valid(&word) && !names.contains(&word) {
                    names.push(word);
                }
            }
            boundary = c.is_whitespace();
        }
    }
    (names, fence.is_none() && ticks == 0)
}

pub fn expand_prompt(home: &Path, cwd: &Path, project: bool, text: &str) -> Option<String> {
    if !text.contains('/') {
        return None;
    }
    let mut names = inline_skills(text).0;
    let mut prompt = text.to_owned();
    if text.starts_with('/') {
        let head = text
            .split_whitespace()
            .next()?
            .trim_start_matches('/')
            .to_ascii_lowercase();
        prompt = expand(home, cwd, project, text)?;
        names.retain(|name| name != &head);
        if names.is_empty() {
            return Some(prompt);
        }
    }
    if names.is_empty() {
        return None;
    }
    let commands = available(home, cwd, project);
    for name in names {
        if let Some(Slash {
            body: Body::Skill(path),
            ..
        }) = commands.get(&name)
        {
            prompt.push_str(&format!(
                "\n\nUse the `{name}` skill: read {} first and follow it.",
                path.display()
            ));
        }
    }
    (prompt != text).then_some(prompt)
}
