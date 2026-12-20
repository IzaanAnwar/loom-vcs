//! Test 25: the normaliser's cases.

use std::path::PathBuf;

use super::*;

struct Copy {
    _dir: tempfile::TempDir,
    live: PathBuf,
    retired: PathBuf,
    outside: PathBuf,
    roots: Roots,
}

fn copy() -> Copy {
    let dir = tempfile::tempdir().unwrap();
    let (live, retired, outside) =
        (dir.path().join("task"), dir.path().join("task.retired-1"), dir.path().join("elsewhere"));
    for folder in [&live, &retired, &outside] {
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/Main.rs"), "fn main() {}").unwrap();
    }
    let roots = Roots {
        generations: vec![(GenId(2), live.clone()), (GenId(1), retired.clone())],
        fold_case: folds_case(dir.path()),
    };
    Copy { _dir: dir, live, retired, outside, roots }
}

/// Whether the file system under `dir` finds a name in another case.
fn folds_case(dir: &Path) -> bool {
    std::fs::write(dir.join("Probe"), "").unwrap();
    dir.join("PROBE").exists()
}

fn touched(generation: u64, path: &str) -> Touched {
    Touched { generation: GenId(generation), path: path.into() }
}

fn normalised(copy: &Copy, paths: &[PathBuf]) -> Dirty {
    normalise(Some(paths), &copy.roots)
}

#[test]
fn a_path_maps_to_the_generation_whose_folder_holds_it() {
    let copy = copy();
    let dirty = normalised(&copy, &[copy.live.join("src/Main.rs"), copy.retired.join("src/Main.rs")]);
    assert_eq!(dirty, Dirty::Paths([touched(2, "src/Main.rs"), touched(1, "src/Main.rs")].into()));
}

#[test]
fn a_tool_that_names_no_paths_is_unknown() {
    assert_eq!(normalise(None, &copy().roots), Dirty::Unknown);
}

#[test]
fn a_relative_path_or_a_generation_root_is_unknown() {
    let copy = copy();
    assert_eq!(normalised(&copy, &[PathBuf::from("src/Main.rs")]), Dirty::Unknown);
    assert_eq!(normalised(&copy, std::slice::from_ref(&copy.live)), Dirty::Unknown);
}

#[test]
fn a_path_outside_the_copy_drops_out() {
    let copy = copy();
    assert_eq!(normalised(&copy, &[copy.outside.join("src/Main.rs")]), Dirty::nothing());
}

#[test]
fn a_removed_path_still_maps_and_dot_dot_through_what_is_gone_means_what_the_platform_makes_of_it() {
    let copy = copy();
    assert_eq!(normalised(&copy, &[copy.live.join("gone/old.txt")]), Dirty::Paths([touched(2, "gone/old.txt")].into()));
    assert_eq!(
        normalised(&copy, &[copy.live.join("src/../src/Main.rs")]),
        Dirty::Paths([touched(2, "src/Main.rs")].into())
    );
    // Windows takes `gone/..` away by its name, so a tool that wrote there wrote `src/Main.rs`; elsewhere `..` climbs
    // out of the missing folder, which names no file.
    let through_gone = match cfg!(windows) {
        true => Dirty::Paths([touched(2, "src/Main.rs")].into()),
        false => Dirty::Unknown,
    };
    assert_eq!(normalised(&copy, &[copy.live.join("gone/../src/Main.rs")]), through_gone);
}

#[cfg(unix)]
#[test]
fn a_path_through_a_link_to_the_copy_maps_to_it() {
    let copy = copy();
    let link = copy.outside.join("link-to-task");
    std::os::unix::fs::symlink(&copy.live, &link).unwrap();
    assert_eq!(normalised(&copy, &[link.join("src/Main.rs")]), Dirty::Paths([touched(2, "src/Main.rs")].into()));
}

#[test]
fn a_name_in_another_case_maps_to_the_name_on_disk_where_the_file_system_folds_case() {
    let copy = copy();
    if !copy.roots.fold_case {
        return;
    }
    let dirty = normalised(&copy, &[copy.live.join("SRC/main.rs")]);
    assert_eq!(dirty, Dirty::Paths([touched(2, "src/Main.rs")].into()));
    let upper_root = PathBuf::from(copy.live.to_string_lossy().to_uppercase());
    assert_eq!(normalised(&copy, &[upper_root.join("src/Main.rs")]), Dirty::Paths([touched(2, "src/Main.rs")].into()));
}

#[test]
fn a_path_in_a_nested_repository_stands_for_its_root_and_the_copys_own_git_folder_drops_out() {
    let copy = copy();
    std::fs::create_dir_all(copy.live.join("vendor/lib/.git")).unwrap();
    std::fs::write(copy.live.join("vendor/lib/x.c"), "").unwrap();
    std::fs::create_dir_all(copy.live.join(".git")).unwrap();
    let dirty = normalised(
        &copy,
        &[copy.live.join("vendor/lib/x.c"), copy.live.join("vendor/lib/.git/HEAD"), copy.live.join(".git/index")],
    );
    assert_eq!(dirty, Dirty::Paths([touched(2, "vendor/lib")].into()));
}

#[cfg(unix)]
#[test]
fn a_name_that_is_not_utf8_is_unknown() {
    use std::os::unix::ffi::OsStrExt as _;
    let copy = copy();
    let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    assert_eq!(normalised(&copy, &[copy.live.join(name)]), Dirty::Unknown);
}

#[test]
fn unions_and_covers() {
    let a = Dirty::Paths([touched(1, "a")].into());
    let ab = a.clone().with(&Dirty::Paths([touched(1, "b")].into()));
    assert!(ab.covers(&a) && !a.covers(&ab));
    assert!(Dirty::Unknown.covers(&ab) && !ab.covers(&Dirty::Unknown));
    assert_eq!(a.with(&Dirty::Unknown), Dirty::Unknown);
    assert_eq!(ab.paths_in(GenId(1)), Some(["a".to_string(), "b".to_string()].into()));
    assert_eq!(ab.paths_in(GenId(2)), Some(BTreeSet::new()));
    assert_eq!(Dirty::Unknown.paths_in(GenId(1)), None);
}
