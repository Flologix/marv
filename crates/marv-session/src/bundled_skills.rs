//! First-party skill sets built into the binary, installed on request into the personal skills folder
//! (`~/.marv/skills/<name>/`): `marv skills add docs` (#309).
//!
//! - `docs`: `docx`, `xlsx`, `pptx` and `pdf`, each a SKILL.md and a Python helper that runs in the sandbox
//!   (python-docx, openpyxl, python-pptx, reportlab). The skills say how to check the library is there and how to
//!   install it for the session (pip needs the network, so the user is asked). Reading documents needs none of
//!   this: `read_file` does it in Rust.
//! - The files are `include_str!`ed, so installing works offline and matches the binary's version.
//! - Installed skills are personal skills like any other: the person chose to add them. They load at the next start
//!   (the system prompt lists skills, and it stays byte-stable within a session).
//! - A file already there with other contents (the person edited it) is left alone unless `force`; the same
//!   contents count as installed.

use std::path::{Path, PathBuf};

/// One skill set: its name, a line for `marv skills add` without a name, and its files (relative to the skills
/// folder).
pub struct SkillSet {
    pub name: &'static str,
    pub about: &'static str,
    pub files: &'static [(&'static str, &'static str)],
}

macro_rules! bundled {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../bundled-skills/docs/", $path)))),*]
    };
}

pub const SETS: &[SkillSet] = &[SkillSet {
    name: "docs",
    about: "create Word, Excel, PowerPoint and PDF files (skills docx, xlsx, pptx, pdf; Python in the sandbox)",
    files: bundled![
        "docx/SKILL.md",
        "docx/scripts/make_docx.py",
        "xlsx/SKILL.md",
        "xlsx/scripts/make_xlsx.py",
        "pptx/SKILL.md",
        "pptx/scripts/make_pptx.py",
        "pdf/SKILL.md",
        "pdf/scripts/make_pdf.py",
    ],
}];

pub fn find(name: &str) -> Option<&'static SkillSet> {
    SETS.iter().find(|s| s.name == name)
}

/// What [`install`] did, file by file (paths as written).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub written: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    /// There with other contents, so not written (without `force`).
    pub kept: Vec<PathBuf>,
}

/// Writes `set`'s files under `skills` (the personal skills folder). Scripts are made executable.
pub fn install(set: &SkillSet, skills: &Path, force: bool) -> std::io::Result<Installed> {
    let mut done = Installed::default();
    for (rel, contents) in set.files {
        let path = skills.join(rel);
        match std::fs::read(&path) {
            Ok(existing) if existing == contents.as_bytes() => {
                done.unchanged.push(path);
                continue;
            }
            Ok(_) if !force => {
                done.kept.push(path);
                continue;
            }
            _ => {}
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Never through a symlink someone left in the skills folder: replace the link itself.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            std::fs::remove_file(&path)?;
        }
        std::fs::write(&path, contents)?;
        if rel.ends_with(".py") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        done.written.push(path);
    }
    Ok(done)
}

/// `marv skills add [<set>] [--force]` and `/skills add …`: what to tell the person. `home` is where `~/.marv/skills`
/// is.
pub fn add(name: Option<&str>, home: &Path, force: bool) -> Result<String, String> {
    let usage = "Add one with `marv skills add <name>` (in Marv: `/skills add <name>`).";
    let Some(name) = name else {
        let sets: Vec<String> = SETS.iter().map(|s| format!("- {}: {}", s.name, s.about)).collect();
        return Ok(format!("Skill sets built into Marv:\n{}\n{usage}", sets.join("\n")));
    };
    let Some(set) = find(name) else {
        let names: Vec<&str> = SETS.iter().map(|s| s.name).collect();
        return Err(format!("There's no skill set called \"{}\". Sets: {}.", marv_core::printable(name), names.join(", ")));
    };
    let skills = crate::skills::skills_dir(home);
    let shown = match skills.strip_prefix(home) {
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => skills.display().to_string(),
    };
    let done = install(set, &skills, force).map_err(|e| format!("Couldn't add the {name} skills to {shown}: {e}"))?;
    let mut names: Vec<&str> = set.files.iter().filter_map(|(rel, _)| rel.split('/').next()).collect();
    names.dedup();
    let mut text = if done.written.is_empty() && done.kept.is_empty() {
        format!("The {name} skills are already in {shown}: {}.", names.join(", "))
    } else {
        format!("Added the {name} skills to {shown}: {}. They load the next time Marv starts.", names.join(", "))
    };
    if !done.kept.is_empty() {
        let kept: Vec<String> = done.kept.iter().map(|p| p.strip_prefix(&skills).unwrap_or(p).display().to_string()).collect();
        text.push_str(&format!(
            "\nKept your own changes to {} (add --force to replace them with Marv's).",
            marv_core::printable(&kept.join(", "))
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{SkillSource, load_skills};
    use crate::worktree::tests::Temp;

    #[test]
    fn installs_the_docs_skills_where_personal_skills_load_from() {
        let home = Temp::new("bundled-skills");
        let skills = crate::skills::skills_dir(&home.0);
        let set = find("docs").unwrap();
        let done = install(set, &skills, false).unwrap();
        assert_eq!(done.written.len(), set.files.len());
        for name in ["docx", "xlsx", "pptx", "pdf"] {
            assert!(skills.join(name).join("SKILL.md").is_file(), "{name}");
        }
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(skills.join("pdf/scripts/make_pdf.py")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);

        let (loaded, problems) = load_skills(None, Some(&home.0));
        assert!(problems.is_empty(), "{problems:?}");
        let mut names: Vec<&str> = loaded.iter().map(|s| s.skill.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["docx", "pdf", "pptx", "xlsx"]);
        assert!(loaded.iter().all(|s| s.source == SkillSource::Personal && !s.skill.files.is_empty()));

        // Again: nothing to do. An edited file is kept, unless forced.
        let again = install(set, &skills, false).unwrap();
        assert_eq!((again.written.len(), again.unchanged.len()), (0, set.files.len()));
        std::fs::write(skills.join("docx/SKILL.md"), "my own version").unwrap();
        let kept = install(set, &skills, false).unwrap();
        assert_eq!(kept.kept, [skills.join("docx/SKILL.md")]);
        assert_eq!(std::fs::read_to_string(skills.join("docx/SKILL.md")).unwrap(), "my own version");
        let forced = install(set, &skills, true).unwrap();
        assert_eq!(forced.written, [skills.join("docx/SKILL.md")]);
        assert!(std::fs::read_to_string(skills.join("docx/SKILL.md")).unwrap().starts_with("---\nname: docx\n"));
    }

    #[test]
    fn a_symlink_in_the_skills_folder_is_replaced_not_written_through() {
        let home = Temp::new("bundled-skills-link");
        let skills = crate::skills::skills_dir(&home.0);
        std::fs::create_dir_all(skills.join("pdf")).unwrap();
        std::fs::write(home.0.join("target.txt"), "keep me").unwrap();
        std::os::unix::fs::symlink(home.0.join("target.txt"), skills.join("pdf/SKILL.md")).unwrap();
        install(find("docs").unwrap(), &skills, true).unwrap();
        assert_eq!(std::fs::read_to_string(home.0.join("target.txt")).unwrap(), "keep me");
        assert!(!std::fs::symlink_metadata(skills.join("pdf/SKILL.md")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn add_says_what_it_did() {
        let home = Temp::new("bundled-skills-add");
        assert!(add(None, &home.0, false).unwrap().contains("- docs: create Word, Excel, PowerPoint and PDF files"));
        assert_eq!(add(Some("nope"), &home.0, false).unwrap_err(), "There's no skill set called \"nope\". Sets: docs.");
        assert_eq!(
            add(Some("docs"), &home.0, false).unwrap(),
            "Added the docs skills to ~/.marv/skills: docx, xlsx, pptx, pdf. They load the next time Marv starts."
        );
        assert_eq!(
            add(Some("docs"), &home.0, false).unwrap(),
            "The docs skills are already in ~/.marv/skills: docx, xlsx, pptx, pdf."
        );
        std::fs::write(home.0.join(".marv/skills/xlsx/scripts/make_xlsx.py"), "# mine").unwrap();
        assert!(
            add(Some("docs"), &home.0, false)
                .unwrap()
                .ends_with("\nKept your own changes to xlsx/scripts/make_xlsx.py (add --force to replace them with Marv's).")
        );
    }

    #[test]
    fn every_bundled_skill_is_short_and_names_its_library_check() {
        for (rel, text) in find("docs").unwrap().files {
            if rel.ends_with("SKILL.md") {
                assert!(text.lines().count() < 100, "{rel}");
                assert!(text.contains("python3 -c \"import ") && text.contains("network: true"), "{rel}");
            }
        }
        assert!(find("nope").is_none());
    }
}
