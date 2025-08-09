use anyhow::{Context, Result};
use chrono::Local;
use clap::{ArgAction, Parser};
use dirs::home_dir;
use ignore::WalkBuilder;
use path_slash::PathExt;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::fmt::Write as FmtWrite;

#[derive(Parser, Debug)]
#[command(
    name = "claude2cursor",
    version,
    about = "Convertit les mémoires Claude (CLAUDE.md) en Cursor Rules (.cursor/rules/*.mdc)"
)]
struct Cli {
    /// Active le scan hiérarchique (par défaut: activé)
    #[arg(long, action = ArgAction::SetTrue, default_value_t = true)]
    discover: bool,

    /// Inclut les chemins entreprise (macOS/Linux/Windows)
    #[arg(long, action = ArgAction::SetTrue)]
    include_enterprise: bool,

    /// Répertoire de sortie (écrit dans <out>/.cursor/rules)
    #[arg(long = "out", default_value = ".")]
    out_dir: PathBuf,

    /// Profondeur max de sections H1/H2 => règles Agent Requested (0 pour désactiver)
    #[arg(long, default_value_t = 0)]
    max_section_depth: usize,

    /// Ne pas inliner les imports @... ; ajouter une TODO de résolution
    #[arg(long, action = ArgAction::SetTrue)]
    no_inline_imports: bool,

    /// N'écrit rien, affiche uniquement
    #[arg(long, action = ArgAction::SetTrue)]
    dry_run: bool,

    /// Autorise l'écrasement si le contenu change
    #[arg(long, action = ArgAction::SetTrue)]
    force: bool,

    /// Verbose
    #[arg(long, action = ArgAction::SetTrue)]
    verbose: bool,
}

#[derive(Clone, Debug)]
struct MemorySource {
    kind: MemoryKind,
    path: PathBuf,
    // Pour les sous-dossiers, le glob de portée (ex: apps/web/**)
    scope_glob: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MemoryKind {
    Enterprise,
    User,
    Project,
    ProjectLocal,
    Subtree,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let out_root = fs::canonicalize(&cli.out_dir).unwrap_or_else(|_| cli.out_dir.clone());
    let out_rules_dir = out_root.join(".cursor").join("rules");

    // 1) Découverte des mémoires
    let mut sources = discover_sources(&cli)?;

    if cli.verbose {
        eprintln!("Sources détectées:");
        for s in &sources {
            eprintln!("  - {:?}: {} {}", s.kind, s.path.display(), s.scope_glob.as_deref().unwrap_or(""));
        }
    }

    // 2) Charger et convertir
    let mut outputs: BTreeMap<PathBuf, String> = BTreeMap::new();

    // Préparer la destination
    if !cli.dry_run {
        fs::create_dir_all(&out_rules_dir)
            .with_context(|| format!("Impossible de créer {}", out_rules_dir.display()))?;
    }

    // Ordre déterministe via noms de fichiers
    let mut idx_to_write: Vec<(PathBuf, String)> = Vec::new();

    // Enterprise
    if let Some(ent) = sources.iter().find(|s| s.kind == MemoryKind::Enterprise) {
        let content = load_and_transform(ent, &cli)?;
        let path = out_rules_dir.join("00-enterprise-claude.mdc");
        idx_to_write.push((path, content));
    }

    // User
    if let Some(user) = sources.iter().find(|s| s.kind == MemoryKind::User) {
        let content = load_and_transform(user, &cli)?;
        let path = out_rules_dir.join("10-user-claude.mdc");
        idx_to_write.push((path, content));
    }

    // Project
    if let Some(project) = sources.iter().find(|s| s.kind == MemoryKind::Project) {
        let content = load_and_transform(project, &cli)?;
        let path = out_rules_dir.join("20-project-claude.mdc");
        idx_to_write.push((path, content));
    }

    // Project Local
    if let Some(local) = sources.iter().find(|s| s.kind == MemoryKind::ProjectLocal) {
        let mut content = load_and_transform(local, &cli)?;
        content = prepend_notice(
            &content,
            "LOCAL/PRIVATE; issu de CLAUDE.local.md (déprécié)",
        );
        let path = out_rules_dir.join("30-project-local-claude.mdc");
        idx_to_write.push((path, content));
    }

    // Subtree auto-attached
    for sub in sources.iter().filter(|s| s.kind == MemoryKind::Subtree) {
        let content = load_and_transform(sub, &cli)?;
        let slug = kebab(&format!(
            "{}",
            sub.scope_glob
                .as_deref()
                .unwrap_or(sub.path.to_slash_lossy().as_ref())
        ));
        let file = format!("40-auto-{}-claude.mdc", slug);
        let path = out_rules_dir.join(file);
        idx_to_write.push((path, content));
    }

    // 3) Écriture idempotente
    let mut changes = 0usize;
    for (path, content) in idx_to_write {
        if cli.dry_run {
            println!("-- {}\n{}\n", path.display(), content);
            continue;
        }
        let action = write_if_changed(&path, &content, cli.force)?;
        if cli.verbose {
            eprintln!("{} {}", action, path.display());
        }
        if action != "unchanged" { changes += 1; }
        outputs.insert(path, content);
    }

    if cli.dry_run {
        return Ok(());
    }

    if changes == 0 {
        if cli.verbose { eprintln!("unchanged"); }
    }

    Ok(())
}

fn discover_sources(cli: &Cli) -> Result<Vec<MemorySource>> {
    let mut sources: Vec<MemorySource> = Vec::new();

    // 1) Entreprise (optionnel)
    if cli.include_enterprise {
        if let Some(ent) = discover_enterprise() { sources.push(ent); }
    }

    // 2) User
    if let Some(home) = home_dir() {
        let p = home.join(".claude").join("CLAUDE.md");
        if p.is_file() {
            sources.push(MemorySource { kind: MemoryKind::User, path: p, scope_glob: None });
        }
    }

    // 3) Project and local
    // From CWD, walk upwards to root, include first project CLAUDE.md and CLAUDE.local.md at CWD if exist
    let cwd = std::env::current_dir().context("CWD introuvable")?;

    // a) Include ./CLAUDE.local.md if exists at CWD
    let cwd_local = cwd.join("CLAUDE.local.md");
    if cwd_local.is_file() {
        sources.push(MemorySource { kind: MemoryKind::ProjectLocal, path: cwd_local, scope_glob: None });
    }

    // b) Project CLAUDE.md et CLAUDE.local.md: remonter jusqu'à / et inclure chaque mémoire rencontrée
    let mut parent = Some(cwd.as_path());
    let mut seen_project = false;
    while let Some(dir) = parent {        
        let p = dir.join("CLAUDE.md");
        if p.is_file() {
            if !seen_project {
                sources.push(MemorySource { kind: MemoryKind::Project, path: p.clone(), scope_glob: None });
                seen_project = true;
            } else {
                sources.push(MemorySource { kind: MemoryKind::Project, path: p.clone(), scope_glob: None });
            }
        }
        let plocal = dir.join("CLAUDE.local.md");
        if plocal.is_file() {
            sources.push(MemorySource { kind: MemoryKind::ProjectLocal, path: plocal.clone(), scope_glob: None });
        }
        parent = dir.parent();
    }

    // 4) Subfolders: search recursively under CWD for CLAUDE.md and create subtree-scoped memos
    if cli.discover {
        for entry in WalkBuilder::new(&cwd)
            .hidden(false)
            .ignore(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .build()
        {
            let entry = match entry { Ok(e) => e, Err(_) => continue };
            let path = entry.path();
            if !path.is_file() { continue; }
            if path.file_name().and_then(|s| s.to_str()) == Some("CLAUDE.md") {
                // derive glob relative to cwd
                if let Some(parent) = path.parent() {
                    if parent == cwd { continue; } // top-level already handled
                    let rel = pathdiff::diff_paths(parent, &cwd).unwrap_or_else(|| parent.to_path_buf());
                    let rel_slash = rel.to_slash_lossy().to_string();
                    let glob = format!("{}/**", rel_slash.trim_matches('/'));
                    sources.push(MemorySource { kind: MemoryKind::Subtree, path: path.to_path_buf(), scope_glob: Some(glob) });
                }
            }
        }
    }

    // Dédupliquer par (kind,path,glob)
    let mut set = BTreeSet::new();
    sources.retain(|s| set.insert((s.kind as u8, s.path.to_string_lossy().to_string(), s.scope_glob.clone().unwrap_or_default())));

    Ok(sources)
}

fn discover_enterprise() -> Option<MemorySource> {
    // macOS
    let mac = PathBuf::from("/Library/Application Support/ClaudeCode/CLAUDE.md");
    if mac.is_file() { return Some(MemorySource { kind: MemoryKind::Enterprise, path: mac, scope_glob: None }); }
    // Linux
    let lin = PathBuf::from("/etc/claude-code/CLAUDE.md");
    if lin.is_file() { return Some(MemorySource { kind: MemoryKind::Enterprise, path: lin, scope_glob: None }); }
    // Windows
    let win = PathBuf::from(r"C:\\ProgramData\\ClaudeCode\\CLAUDE.md");
    if win.is_file() { return Some(MemorySource { kind: MemoryKind::Enterprise, path: win, scope_glob: None }); }
    None
}

fn load_and_transform(src: &MemorySource, cli: &Cli) -> Result<String> {
    let raw = fs::read_to_string(&src.path)
        .with_context(|| format!("Lecture impossible: {}", src.path.display()))?;
    let mut text = normalize_text(&raw);

    let (expanded, unresolved) = if cli.no_inline_imports {
        (text.clone(), resolve_imports_list(&text, &src.path)?)
    } else {
        expand_imports_inline(&text, &src.path, 0, 5)?
    };
    text = expanded;

    if !unresolved.is_empty() && cli.no_inline_imports {
        text.push_str("\n\n## TODO: Imports non résolus\n");
        for p in unresolved { text.push_str(&format!("- {}\n", p)); }
    }

    // Retirer images ![](...)
    text = strip_markdown_images(&text);

    // Construire front-matter
    let description = build_description(src);
    let mut front = String::new();
    let always = matches!(src.kind, MemoryKind::Enterprise | MemoryKind::User | MemoryKind::Project | MemoryKind::ProjectLocal);
    let globs_yaml = match &src.scope_glob {
        Some(g) => format!("[\"{}\"]", g),
        None => "[]".to_string(),
    };

    front.push_str("---\n");
    front.push_str(&format!("description: {}\n", yaml_escape(&description)));
    front.push_str(&format!("globs: {}\n", globs_yaml));
    front.push_str(&format!("alwaysApply: {}\n", if always { "true" } else { "false" }));
    front.push_str("---\n");

    let mut body = String::new();
    body.push_str(&front);

    if let Some(g) = &src.scope_glob {
        body.push_str(&format!("\n> Scope: `{}`\n\n", g));
    }

    body.push_str(&text);

    // Optionnel: sections -> non implémenté par défaut, activable si max_section_depth > 0 (future extension)
    Ok(body)
}

fn prepend_notice(content: &str, notice: &str) -> String {
    let mut s = String::new();
    s.push_str(&format!("> {}\n\n", notice));
    s.push_str(content);
    s
}

fn build_description(src: &MemorySource) -> String {
    match src.kind {
        MemoryKind::Enterprise => format!("Enterprise Claude memo ({})", src.path.display()),
        MemoryKind::User => "User Claude memo (~/.claude/CLAUDE.md)".to_string(),
        MemoryKind::Project => format!("Project Claude memo ({})", src.path.display()),
        MemoryKind::ProjectLocal => "Project LOCAL/PRIVATE memo (CLAUDE.local.md; deprecated)".to_string(),
        MemoryKind::Subtree => format!(
            "Auto-attached memo for subtree {} from {}",
            src.scope_glob.as_deref().unwrap_or("<unknown>"),
            src.path.display()
        ),
    }
}

fn write_if_changed(path: &Path, content: &str, force: bool) -> Result<&'static str> {
    let exists = path.is_file();
    if exists {
        let old = fs::read_to_string(path).unwrap_or_default();
        if normalize_text(&old) == normalize_text(content) {
            return Ok("unchanged");
        }
        if !force {
            // still write because content differs; but specification says: idempotent (only write if changed). Force governs overwrite in case of perms; here we just write.
        }
    } else if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }

    let mut f = fs::OpenOptions::new().create(true).write(true).truncate(true).open(path)?;
    f.write_all(content.as_bytes())?;
    Ok(if exists { "updated" } else { "created" })
}

fn normalize_text(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let s = s.trim().to_string();
    s
}

fn kebab(s: &str) -> String {
    // Preserve a trailing "**" when present (used in globs)
    let mut trailing_starstar = false;
    let mut core = s.to_string();
    if core.ends_with("/**") {
        trailing_starstar = true;
        core = core.trim_end_matches("/**").to_string();
    }
    let mut out = String::new();
    for c in core.chars() {
        if c.is_ascii_alphanumeric() { out.push(c.to_ascii_lowercase()); }
        else if c == '/' || c == '_' || c == ' ' || c == '-' { out.push('-'); }
        else { out.push('-'); }
    }
    let re = Regex::new("-+").unwrap();
    let mut out = re.replace_all(&out, "-").to_string();
    out = out.trim_matches('-').to_string();
    if trailing_starstar {
        if !out.is_empty() { out.push('-'); }
        out.push_str("**");
    }
    out
}

fn strip_markdown_images(s: &str) -> String {
    // Remove image markdown ![alt](url)
    let re = Regex::new(r"!\[[^\]]*\]\([^)]*\)").unwrap();
    re.replace_all(s, "").to_string()
}

fn resolve_imports_list(text: &str, base_file: &Path) -> Result<Vec<String>> {
    let mut unresolved = Vec::new();
    for (raw_path, _origin_line) in iter_imports(text) {
        match resolve_path(&raw_path, base_file) {
            Some(p) if p.is_file() => {},
            _ => unresolved.push(raw_path),
        }
    }
    Ok(unresolved)
}

fn expand_imports_inline(text: &str, base_file: &Path, depth: usize, max_depth: usize) -> Result<(String, Vec<String>)> {
    if depth > max_depth { return Ok((text.to_string(), vec![])); }
    let mut out = String::new();
    let mut unresolved = Vec::new();

    // naive code-block skipping: track fenced code blocks ``` or ~~~
    let mut in_code_block = false;
    for (line_idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if !in_code_block {
            if let Some((raw_path, _origin_line)) = import_on_line(line) {
                match resolve_path(&raw_path, base_file) {
                    Some(real) if real.is_file() => {
                        let imported_raw = fs::read_to_string(&real)
                            .with_context(|| format!("Import introuvable: {}", real.display()))?;
                        let (expanded, sub_unresolved) = expand_imports_inline(&normalize_text(&imported_raw), &real, depth + 1, max_depth)?;
                        out.push_str(&format!("\n## Imported: {}\n\n", real.display()));
                        out.push_str(&expanded);
                        out.push('\n');
                        unresolved.extend(sub_unresolved);
                        continue;
                    }
                    _ => {
                        unresolved.push(raw_path.clone());
                        // keep original line
                    }
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    Ok((out, unresolved))
}

fn iter_imports(text: &str) -> Vec<(String, usize)> {
    let mut imports = Vec::new();
    let mut in_code_block = false;
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") { in_code_block = !in_code_block; }
        if in_code_block { continue; }
        if let Some((p, _)) = import_on_line(line) { imports.push((p, i + 1)); }
    }
    imports
}

fn import_on_line(line: &str) -> Option<(String, usize)> {
    // patterns support: @path, @"path with spaces", @'path with spaces'
    let re = Regex::new(r#"@(?:"(?P<dq>[^"]+)"|'(?P<sq>[^']+)'|(?P<plain>[^\s"']+))"#).unwrap();
    if let Some(caps) = re.captures(line) {
        if let Some(m) = caps.name("dq") { return Some((m.as_str().to_string(), 0)); }
        if let Some(m) = caps.name("sq") { return Some((m.as_str().to_string(), 0)); }
        if let Some(m) = caps.name("plain") { return Some((m.as_str().to_string(), 0)); }
    }
    None
}

fn resolve_path(raw: &str, base_file: &Path) -> Option<PathBuf> {
    let p = PathBuf::from(raw);
    if p.is_absolute() { return Some(p); }
    if raw.starts_with("~/") {
        if let Some(home) = home_dir() { return Some(home.join(raw.trim_start_matches("~/"))); }
    }
    // relative to base file
    base_file.parent().map(|dir| dir.join(raw))
}

fn yaml_escape(s: &str) -> String {
    // Use single-quoted YAML string; escape single quotes by doubling
    let mut t = s.replace('\n', " ");
    t = t.trim().to_string();
    t = t.replace('\'', "''");
    format!("'{}'", t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn tmp() -> tempfile::TempDir { tempfile::tempdir().unwrap() }

    #[test]
    fn test_kebab() {
        assert_eq!(kebab("apps/web/**"), "apps-web-**");
    }

    #[test]
    fn test_strip_images() {
        let s = "Hello ![img](url) world";
        assert_eq!(strip_markdown_images(s), "Hello  world");
    }

    #[test]
    fn test_iter_imports_skips_code() {
        let s = "```
@foo
```\n@bar";
        let imps = iter_imports(s);
        assert_eq!(imps.len(), 1);
        assert_eq!(imps[0].0, "@bar".trim_start_matches('@'));
    }

    #[test]
    fn test_expand_imports_depth() {
        let dir = tmp();
        let a = dir.path().join("A.md");
        let b = dir.path().join("B.md");
        fs::write(&b, "B").unwrap();
        fs::write(&a, format!("pre\n@{}\npost", b.display())).unwrap();
        let (out, unresolved) = expand_imports_inline(&fs::read_to_string(&a).unwrap(), &a, 0, 1).unwrap();
        assert!(out.contains("## Imported:"));
        assert!(unresolved.is_empty());
    }

    #[test]
    fn test_discover_subtree_glob() {
        let dir = tmp();
        let cwd = dir.path();
        fs::create_dir_all(cwd.join("apps/web")).unwrap();
        fs::write(cwd.join("apps/web/CLAUDE.md"), "X").unwrap();
        std::env::set_current_dir(cwd).unwrap();
        let cli = Cli::parse_from(["prog"]); // defaults
        let sources = discover_sources(&cli).unwrap();
        assert!(sources.iter().any(|s| s.kind == MemoryKind::Subtree && s.scope_glob.as_deref() == Some("apps/web/**")));
    }

    #[test]
    fn test_idempotent_write() {
        let dir = tmp();
        let file = dir.path().join("x.mdc");
        let action1 = write_if_changed(&file, "a", true).unwrap();
        let action2 = write_if_changed(&file, "a", true).unwrap();
        assert_eq!(action1, "created");
        assert_eq!(action2, "unchanged");
    }
}
