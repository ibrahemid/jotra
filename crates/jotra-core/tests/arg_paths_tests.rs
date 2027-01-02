use jotra_core::file_ops::{arg_folder_from_iter, arg_paths_from_iter};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn os(s: &str) -> OsString {
    OsString::from(s)
}

#[test]
fn returns_empty_for_empty_iter() {
    let paths: Vec<PathBuf> = arg_paths_from_iter(Vec::<OsString>::new());
    assert!(paths.is_empty());
}

#[test]
fn keeps_existing_real_files() {
    let dir = tempfile::TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.md");
    std::fs::write(&a, "alpha").unwrap();
    std::fs::write(&b, "beta").unwrap();

    let iter = vec![OsString::from(&a), OsString::from(&b)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 2);
    assert!(paths.iter().any(|p| p.ends_with("a.txt")));
    assert!(paths.iter().any(|p| p.ends_with("b.md")));
}

#[test]
fn a_file_uri_opens_the_file_it_names() {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("plan for today.md");
    std::fs::write(&file, "x").unwrap();
    let uri = url::Url::from_file_path(&file).unwrap();
    assert!(uri.as_str().contains("%20"));

    let from_uri = arg_paths_from_iter(vec![os(uri.as_str())]);
    assert_eq!(from_uri, arg_paths_from_iter(vec![OsString::from(&file)]));
    assert_eq!(from_uri.len(), 1);
    let on_localhost = uri.as_str().replacen("file://", "file://localhost", 1);
    assert_eq!(arg_paths_from_iter(vec![os(&on_localhost)]), from_uri);
    assert!(arg_paths_from_iter(vec![os("file://elsewhere/plan.md")]).is_empty());
    assert!(arg_paths_from_iter(vec![os("jotra://open?path=plan.md")]).is_empty());
}

#[test]
fn drops_non_existent_paths() {
    let dir = tempfile::TempDir::new().unwrap();
    let real = dir.path().join("real.txt");
    std::fs::write(&real, "x").unwrap();
    let bogus = dir.path().join("definitely-not-there.txt");

    let iter = vec![OsString::from(&bogus), OsString::from(&real)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("real.txt"));
}

#[test]
fn drops_flag_arguments() {
    let dir = tempfile::TempDir::new().unwrap();
    let real = dir.path().join("real.txt");
    std::fs::write(&real, "x").unwrap();

    let iter = vec![
        os("--foo"),
        os("--verbose"),
        os("-h"),
        OsString::from(&real),
    ];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("real.txt"));
}

#[test]
fn drops_directories() {
    let dir = tempfile::TempDir::new().unwrap();
    let f = dir.path().join("file.txt");
    std::fs::write(&f, "x").unwrap();

    let iter = vec![OsString::from(dir.path()), OsString::from(&f)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("file.txt"));
}

#[test]
fn absolute_inputs_remain_absolute() {
    let dir = tempfile::TempDir::new().unwrap();
    let f = dir.path().join("file.txt");
    std::fs::write(&f, "x").unwrap();

    let iter = vec![OsString::from(&f)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 1);
    assert!(
        paths[0].is_absolute(),
        "expected absolute, got {:?}",
        paths[0]
    );
    assert!(paths[0].ends_with("file.txt"));
}

#[test]
fn preserves_order() {
    let dir = tempfile::TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    let c = dir.path().join("c.txt");
    std::fs::write(&a, "1").unwrap();
    std::fs::write(&b, "2").unwrap();
    std::fs::write(&c, "3").unwrap();

    let iter = vec![OsString::from(&b), OsString::from(&a), OsString::from(&c)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 3);
    assert!(paths[0].ends_with("b.txt"));
    assert!(paths[1].ends_with("a.txt"));
    assert!(paths[2].ends_with("c.txt"));
}

#[test]
fn deduplicates_repeated_paths() {
    let dir = tempfile::TempDir::new().unwrap();
    let a = dir.path().join("a.txt");
    std::fs::write(&a, "1").unwrap();

    let iter = vec![OsString::from(&a), OsString::from(&a), OsString::from(&a)];
    let paths = arg_paths_from_iter(iter);

    assert_eq!(paths.len(), 1);
}

/// `name` in `dir`, made, with the spelling a launch reads it in.
fn folder_in(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let folder = dir.join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("inside.txt");
    std::fs::write(&file, "x").unwrap();
    let resolved = arg_paths_from_iter([OsString::from(&file)])[0]
        .parent()
        .expect("the folder of a file")
        .to_path_buf();
    (folder, resolved)
}

#[test]
fn the_last_folder_given_is_the_one_answered() {
    let dir = tempfile::TempDir::new().unwrap();
    let (first, first_resolved) = folder_in(dir.path(), "first");
    let (last, last_resolved) = folder_in(dir.path(), "last");
    let file = dir.path().join("plan.md");
    std::fs::write(&file, "x").unwrap();
    let args = |paths: &[&PathBuf]| -> Vec<OsString> { paths.iter().map(OsString::from).collect() };

    assert_eq!(
        arg_folder_from_iter(args(&[&first, &file])),
        Some(first_resolved)
    );
    assert_eq!(
        arg_folder_from_iter(args(&[&first, &file, &last])),
        Some(last_resolved)
    );
}

#[test]
fn a_folder_beside_files_leaves_the_files_to_open() {
    let dir = tempfile::TempDir::new().unwrap();
    let (folder, resolved) = folder_in(dir.path(), "project");
    let file = dir.path().join("plan.md");
    std::fs::write(&file, "x").unwrap();
    let args = vec![OsString::from(&folder), OsString::from(&file)];

    assert_eq!(arg_folder_from_iter(args.clone()), Some(resolved));
    let files = arg_paths_from_iter(args);
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("plan.md"));
}

#[test]
fn a_launch_that_names_no_folder_answers_none() {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("plan.md");
    std::fs::write(&file, "x").unwrap();

    assert_eq!(arg_folder_from_iter(Vec::<OsString>::new()), None);
    assert_eq!(
        arg_folder_from_iter(vec![
            os(""),
            os("--login"),
            os("-v"),
            OsString::from(&file),
            os("jotra://open?path=plan.md"),
        ]),
        None
    );
}

#[test]
fn a_folder_that_is_gone_is_passed_over() {
    let dir = tempfile::TempDir::new().unwrap();
    let (kept, resolved) = folder_in(dir.path(), "kept");
    let gone = dir.path().join("gone");

    assert_eq!(arg_folder_from_iter(vec![OsString::from(&gone)]), None);
    assert_eq!(
        arg_folder_from_iter(vec![OsString::from(&kept), OsString::from(&gone)]),
        Some(resolved)
    );
}

#[test]
fn a_folder_uri_names_the_folder() {
    let dir = tempfile::TempDir::new().unwrap();
    let (folder, resolved) = folder_in(dir.path(), "my project");
    let uri = url::Url::from_directory_path(&folder).unwrap();
    assert!(uri.as_str().ends_with("/my%20project/"));

    assert_eq!(arg_folder_from_iter(vec![os(uri.as_str())]), Some(resolved));
    assert_eq!(arg_folder_from_iter(vec![os("file://elsewhere/")]), None);
}

#[test]
fn a_relative_folder_is_read_from_the_working_folder() {
    let here = arg_folder_from_iter(vec![os(".")]).expect("the working folder");

    assert!(here.is_absolute(), "{here:?}");
    assert_eq!(
        here.canonicalize().unwrap(),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
}
