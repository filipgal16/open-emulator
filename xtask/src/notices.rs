//! `cargo xtask notices`: the list of everything open-emulator is built from, `THIRD-PARTY-NOTICES.md`. And the
//! licence texts that go into the installer beside it, which their authors ask for.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Where the list begins and ends in the file. What is around it is written by hand.
const LIST: &str = "Total: ";
const AFTER: &str = "## Fonts";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Package {
    name: String,
    version: String,
    licence: String,
    authors: Vec<String>,
    folder: PathBuf,
}

fn metadata(root: &Path, arguments: &[&str]) -> Result<Value, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked"])
        .args(arguments)
        .current_dir(root)
        .output()
        .map_err(|e| format!("could not run cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!("cargo metadata failed: {}", String::from_utf8_lossy(&output.stderr)));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("cargo metadata made no sense: {e}"))
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

/// Every package of others in `metadata`, by its id.
fn packages(metadata: &Value) -> BTreeMap<String, Package> {
    let all = metadata["packages"].as_array().into_iter().flatten();
    // Those of this workspace come from no registry.
    all.filter(|package| package["source"].is_string())
        .map(|package| {
            let authors = package["authors"].as_array().into_iter().flatten().filter_map(|author| author.as_str().map(str::to_owned)).collect();
            let found = Package {
                name: text(package, "name"),
                version: text(package, "version"),
                licence: package["license"].as_str().unwrap_or("see its own files").to_owned(),
                authors,
                folder: Path::new(&text(package, "manifest_path")).parent().unwrap_or(Path::new("")).to_owned(),
            };
            (text(package, "id"), found)
        })
        .collect()
}

/// The packages that end up in the two programs: what they are linked with, not what only builds them.
fn linked(metadata: &Value) -> Vec<Package> {
    let packages = packages(metadata);
    let nodes: BTreeMap<String, &Value> =
        metadata["resolve"]["nodes"].as_array().into_iter().flatten().map(|node| (text(node, "id"), node)).collect();
    let is_root = |package: &&Value| matches!(package["name"].as_str(), Some("oe-ui" | "oe-vmm"));
    let mut left: Vec<String> = metadata["packages"].as_array().into_iter().flatten().filter(is_root).map(|package| text(package, "id")).collect();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(id) = left.pop() {
        let Some(node) = nodes.get(&id).filter(|_| seen.insert(id.clone())) else { continue };
        for dependency in node["deps"].as_array().into_iter().flatten() {
            // A normal one has no kind; the others are for tests and for building.
            if dependency["dep_kinds"].as_array().into_iter().flatten().any(|kind| kind["kind"].is_null()) {
                left.push(text(dependency, "pkg"));
            }
        }
    }
    let mut linked: Vec<Package> = seen.iter().filter_map(|id| packages.get(id).cloned()).collect();
    linked.sort();
    linked
}

/// The files in a package's folder that its authors want passed on.
fn licence_files(folder: &Path) -> Vec<PathBuf> {
    let is_one = |path: &Path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        ["licen", "copying", "copyright", "notice", "unlicense"].iter().any(|start| name.starts_with(start))
    };
    let list = |folder: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
    };
    let mut files: Vec<PathBuf> = list(folder).into_iter().filter(|path| is_one(path)).collect();
    let inside: Vec<PathBuf> = files.iter().filter(|path| path.is_dir()).flat_map(|folder| list(folder)).collect();
    files.extend(inside);
    files.retain(|path| path.is_file() && path.extension().is_none_or(|extension| extension != "rs"));
    files.sort();
    files
}

/// The licences of everything in the programs, each once, with the names of those that are under it.
pub fn licence_texts(root: &Path) -> Result<String, String> {
    let linked = linked(&metadata(root, &["--filter-platform", "x86_64-pc-windows-msvc"])?);
    // The same text comes with other line ends and indents. Which of them is shown does not matter.
    let mut texts: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    let mut without = String::new();
    for package in &linked {
        let label = format!("{} {}", package.name, package.version);
        let files = licence_files(&package.folder);
        if files.is_empty() {
            let authors = if package.authors.is_empty() { format!("the authors of {}", package.name) } else { package.authors.join(", ") };
            let _ = writeln!(without, "  {label}: {}. Copyright (c) {authors}", package.licence);
        }
        for file in files {
            let words = std::fs::read(&file).map_err(|e| format!("could not read {}: {e}", file.display()))?;
            let words = String::from_utf8_lossy(&words).replace('\r', "").trim().to_owned();
            let key = words.split_whitespace().collect::<Vec<_>>().join(" ");
            let (_, users) = texts.entry(key).or_insert((words, Vec::new()));
            if !users.contains(&label) {
                users.push(label.clone());
            }
        }
    }
    if linked.is_empty() || texts.is_empty() {
        return Err("cargo metadata named nothing that the programs are built from".to_owned());
    }
    let mut out = String::from(
        "open-emulator is built from the work of many others. These are their licences.\n\
         THIRD-PARTY-NOTICES.md has the list by licence, and that of the font.\n\n\
         The programs also contain Rust's own library, under MIT or Apache-2.0:\n\
         Copyright (c) The Rust Project Contributors.\n\n\
         These come without a file of their own. The texts of the licences they name are below:\n\n",
    );
    out.push_str(&without);
    let mut texts: Vec<_> = texts.into_values().collect();
    texts.sort_by(|(_, one), (_, other)| other.len().cmp(&one.len()).then_with(|| one.cmp(other)));
    for (words, users) in texts {
        let _ = write!(out, "\n{}\n{}\n\n{words}\n", "=".repeat(80), users.join(", "));
    }
    Ok(out)
}

/// The list itself: how many are under which licence, then their names.
fn list(packages: &[Package]) -> String {
    let mut by_licence: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
    for package in packages {
        by_licence.entry(&package.licence).or_default().push(package);
    }
    let mut groups: Vec<_> = by_licence.into_iter().collect();
    groups.sort_by(|(one, first), (other, second)| second.len().cmp(&first.len()).then_with(|| one.cmp(other)));
    let mut out = format!("{LIST}{} crates, {} distinct licence expressions.\n\n## Summary\n\n| Licence | Crates |\n|---|---|\n", packages.len(), groups.len());
    for (licence, packages) in &groups {
        let _ = writeln!(out, "| {licence} | {} |", packages.len());
    }
    for (licence, packages) in &groups {
        let _ = write!(out, "\n## {licence}\n\n");
        for package in packages {
            let _ = writeln!(out, "- {} {}", package.name, package.version);
        }
    }
    out.push('\n');
    out
}

/// The file with a new list in the place of the old one.
fn replaced(file: &str, list: &str) -> Option<String> {
    let start = file.find(LIST)?;
    let end = start + file[start..].find(AFTER)?;
    Some(format!("{}{list}{}", &file[..start], &file[end..]))
}

pub fn run(_: &[String]) -> Result<(), String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask sits in the workspace root");
    let path = root.join("THIRD-PARTY-NOTICES.md");
    let file = std::fs::read_to_string(&path).map_err(|e| format!("could not read {}: {e}", path.display()))?.replace('\r', "");
    let mut packages: Vec<Package> = packages(&metadata(root, &[])?).into_values().collect();
    packages.sort();
    let new = replaced(&file, &list(&packages)).ok_or("THIRD-PARTY-NOTICES.md has no list to replace")?;
    std::fs::write(&path, new).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    println!("{} crates are in {}", packages.len(), path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packages of others in `Cargo.lock`, as the list writes them.
    fn locked(lock: &str) -> Vec<String> {
        let value = |block: &str, key: &str| {
            block.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(" = \"")?.strip_suffix('"').map(str::to_owned))
        };
        let blocks = lock.split("[[package]]").skip(1).filter(|block| block.contains("\nsource = "));
        blocks.filter_map(|block| Some(format!("- {} {}", value(block, "name")?, value(block, "version")?))).collect()
    }

    #[test]
    fn the_notices_name_everything_in_the_lock_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap().replace('\r', "");
        let (lock, notices) = (read("Cargo.lock"), read("THIRD-PARTY-NOTICES.md"));
        let locked = locked(&lock);
        assert!(locked.len() > 100);
        let missing: Vec<_> = locked.iter().filter(|line| !notices.lines().any(|known| known == line.as_str())).collect();
        assert!(missing.is_empty(), "run `cargo xtask notices`: {missing:?}");
        let gone: Vec<_> = notices.lines().filter(|line| line.starts_with("- ") && !locked.iter().any(|known| known == line)).collect();
        assert!(gone.is_empty(), "run `cargo xtask notices`: {gone:?}");
    }

    #[test]
    fn the_list_takes_the_place_of_the_old_one() {
        let package = |name: &str, licence: &str| Package {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            licence: licence.to_owned(),
            authors: Vec::new(),
            folder: PathBuf::new(),
        };
        let list = list(&[package("a", "ISC"), package("b", "MIT"), package("c", "MIT")]);
        let file = replaced("Words.\n\nTotal: 9 crates\n\n## Zlib\n\n- old 1.0.0\n\n## Fonts\n\nInter\n", &list).unwrap();
        assert_eq!(
            file,
            "Words.\n\nTotal: 3 crates, 2 distinct licence expressions.\n\n## Summary\n\n| Licence | Crates |\n|---|---|\n| MIT | 2 |\n| ISC | 1 |\n\n\
             ## MIT\n\n- b 1.0.0\n- c 1.0.0\n\n## ISC\n\n- a 1.0.0\n\n## Fonts\n\nInter\n"
        );
    }
}
