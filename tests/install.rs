//! `./install` and `./install rollback`, with a pretend cargo and every directory a temporary one.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::Dirs;

struct Install {
    dirs: Dirs,
    bindir: PathBuf,
    /// What the pretend cargo was asked.
    asked: PathBuf,
}

fn write_program(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Install {
    fn new() -> Install {
        let dirs = Dirs::new();
        let bindir = dirs.work.join("a bin");
        let asked = dirs.work.join("asked");
        let cargo = format!("#!/bin/sh\necho \"$@\" >>'{}'\nexit ${{CARGO_FAILS:-0}}\n", asked.display());
        write_program(&dirs.work.join("pretend/cargo"), &cargo);
        Install { dirs, bindir, asked }
    }

    /// What the next build makes.
    fn build_makes(&self, version: &str) {
        let built = self.dirs.work.join("target/release/feet");
        write_program(&built, &format!("#!/bin/sh\necho {version}\n"));
    }

    fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
        let mut command = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/install"));
        command.args(args);
        self.dirs.env(&mut command);
        let path = format!("{}:/usr/bin:/bin", self.dirs.work.join("pretend").display());
        command.env("PATH", path).env("BINDIR", &self.bindir);
        command.env("CARGO_TARGET_DIR", self.dirs.work.join("target")).envs(env.iter().copied());
        let output = command.output().unwrap();
        let said = [output.stdout, output.stderr].concat();
        (output.status.success(), String::from_utf8(said).unwrap())
    }

    fn run(&self, args: &[&str]) -> String {
        let (worked, said) = self.run_with(args, &[]);
        assert!(worked, "./install {args:?}: {said}");
        said
    }

    /// What the installed feet says, or nothing when there is none.
    fn installed(&self) -> Option<String> {
        let feet = self.bindir.join("feet");
        let output = Command::new(&feet).output().ok()?;
        assert_eq!(fs::metadata(&feet).unwrap().permissions().mode() & 0o777, 0o755);
        Some(String::from_utf8(output.stdout).unwrap().trim().to_string())
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.bindir).into_iter().flatten();
        let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

#[test]
fn the_window_is_built_and_put_into_the_directory() {
    let install = Install::new();
    install.build_makes("one");
    let said = install.run(&[]);
    assert_eq!(install.installed().as_deref(), Some("one"));
    assert_eq!(install.names(), ["feet"]);
    let asked = fs::read_to_string(&install.asked).unwrap();
    assert_eq!(asked, "build --release --offline --locked --features window\n");
    assert!(said.contains("feet window") && said.contains("feet attach"), "{said}");
    // The directory is not on PATH, and that is said.
    assert!(said.contains("not on PATH"), "{said}");
}

#[test]
fn feet_is_listed_among_the_terminals_and_taken_off_with_the_last_rollback() {
    let install = Install::new();
    let entry = install.dirs.home.join(".local/share/applications/feet.desktop");
    install.build_makes("one");
    install.run(&[]);
    let text = fs::read_to_string(&entry).unwrap();
    for line in ["[Desktop Entry]", "Exec=feet", "Terminal=false", "Categories=System;TerminalEmulator;"] {
        assert!(text.lines().any(|l| l == line), "{line} is missing in:\n{text}");
    }
    // An entry that went missing is put back, also when the program is installed already.
    fs::rename(&entry, install.dirs.work.join("moved away")).unwrap();
    install.run(&[]);
    assert!(entry.is_file());
    install.build_makes("two");
    install.run(&[]);
    install.run(&["rollback"]);
    assert!(entry.is_file(), "a feet is still installed");
    // $XDG_DATA_HOME is where entries go when it is set.
    let other = install.dirs.work.join("data");
    let (worked, said) = install.run_with(&[], &[("XDG_DATA_HOME", other.to_str().unwrap())]);
    assert!(worked, "{said}");
    assert!(other.join("applications/feet.desktop").is_file());
}

#[test]
fn rollback_brings_back_the_one_before() {
    let install = Install::new();
    install.build_makes("one");
    install.run(&[]);
    install.build_makes("two");
    install.run(&[]);
    assert_eq!(install.installed().as_deref(), Some("two"));
    // Installing the same again does not make it its own predecessor.
    assert!(install.run(&[]).contains("already installed"));
    install.run(&["rollback"]);
    assert_eq!(install.installed().as_deref(), Some("one"));
    // Nothing is thrown away: the one that was taken back is beside it.
    let aside = Command::new(install.bindir.join("feet.rolled-back")).output().unwrap();
    assert_eq!(aside.stdout, b"two\n");
}

#[test]
fn rollback_after_the_first_install_takes_feet_away_without_deleting_it() {
    let install = Install::new();
    install.build_makes("one");
    install.run(&[]);
    install.run(&["rollback"]);
    assert_eq!(install.names(), ["feet.rolled-back"]);
    assert!(!install.dirs.home.join(".local/share/applications/feet.desktop").exists());
    let (worked, said) = install.run_with(&["rollback"], &[]);
    assert!(!worked && said.contains("nothing to roll back"), "{said}");
    assert_eq!(install.names(), ["feet.rolled-back"]);
}

#[test]
fn a_build_that_fails_and_a_word_it_does_not_know_change_nothing() {
    let install = Install::new();
    install.build_makes("one");
    install.run(&[]);
    install.build_makes("two");
    for (args, env) in [(&[][..], &[("CARGO_FAILS", "1")][..]), (&["rolback"], &[]), (&["rollback", "x"], &[])] {
        let (worked, said) = install.run_with(args, env);
        assert!(!worked, "{args:?}: {said}");
        assert_eq!(install.installed().as_deref(), Some("one"));
        assert_eq!(install.names(), ["feet"]);
    }
    assert!(install.run(&["--help"]).contains("rollback"));
    assert_eq!(install.names(), ["feet"]);
}

#[test]
fn without_a_directory_named_it_is_the_one_in_the_home_directory() {
    let install = Install::new();
    install.build_makes("one");
    let (worked, said) = install.run_with(&[], &[("BINDIR", "")]);
    assert!(worked, "{said}");
    assert!(install.dirs.home.join(".local/bin/feet").is_file());
}
