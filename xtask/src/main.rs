//! `cargo xtask check` runs what a change must pass, cheapest first: comments in plain
//! ASCII but for diagrams, rustfmt, clippy and rustdoc with warnings as errors, a lockfile that is up to date,
//! the tests (nextest when it is installed, the doctests through cargo test since nextest
//! runs none), a build of every fuzz target when cargo-fuzz is installed, what Miri can run
//! of the crates with raw memory when it is installed, the proofs of stein-io and stein-arena when Kani is,
//! and the TLA+ models of stein-io when TLC is.
//! Every feature is on, so the h3 client and the json oracle are checked too. stein-json is also built without its default
//! features for a target with no standard library, when that target is installed.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

#[derive(Debug)]
enum XtaskError {
    Usage,
    Spawn(String, std::io::Error),
    Failed(String),
    Unreached(String),
    Read(PathBuf, std::io::Error),
    Write(PathBuf, std::io::Error),
    NonAscii(Vec<String>),
}

impl fmt::Display for XtaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            XtaskError::Usage => write!(f, "usage: cargo xtask check"),
            XtaskError::Spawn(step, e) => write!(f, "{step} did not start, {e}"),
            XtaskError::Failed(step) => write!(f, "{step} failed"),
            XtaskError::Unreached(step) => {
                write!(f, "{step} passed without reaching every cover")
            }
            XtaskError::Read(path, e) => write!(f, "{} {e}", path.display()),
            XtaskError::Write(path, e) => write!(f, "{} not written, {e}", path.display()),
            XtaskError::NonAscii(at) => {
                write!(
                    f,
                    "comments with characters that are not ASCII or a diagram's:"
                )?;
                at.iter().try_for_each(|a| write!(f, "\n  {a}"))
            }
        }
    }
}

impl std::error::Error for XtaskError {}

fn main() -> ExitCode {
    let r = match std::env::args().nth(1).as_deref() {
        Some("check") => check(),
        _ => Err(XtaskError::Usage),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn check() -> Result<(), XtaskError> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut bad = Vec::new();
    ascii(&root, &root, &mut bad)?;
    if !bad.is_empty() {
        return Err(XtaskError::NonAscii(bad));
    }
    let all = ["--workspace", "--all-features"];
    cargo(&root, "rustfmt", &["fmt", "--all", "--check"], None)?;
    let clippy = [
        &["clippy", "--locked", "--all-targets"][..],
        &all,
        &["--", "-D", "warnings"],
    ]
    .concat();
    cargo(&root, "clippy", &clippy, None)?;
    let doc = [&["doc", "--no-deps"][..], &all].concat();
    cargo(
        &root,
        "rustdoc",
        &doc,
        Some(("RUSTDOCFLAGS", "-D warnings")),
    )?;
    if installed(&root, "nextest") {
        cargo(
            &root,
            "tests",
            &[&["nextest", "run"][..], &all].concat(),
            None,
        )?;
        cargo(
            &root,
            "doctests",
            &[&["test", "--doc"][..], &all].concat(),
            None,
        )?;
    } else {
        cargo(&root, "tests", &[&["test"][..], &all].concat(), None)?;
    }
    no_std(&root)?;
    if installed(&root, "fuzz") {
        cargo(&root, "fuzz build", &["fuzz", "build"], None)?;
    } else {
        eprintln!("xtask: fuzz build skipped, cargo-fuzz is not installed");
    }
    miri(&root)?;
    kani(&root, "stein-io")?;
    kani(&root, "stein-arena")?;
    models(&root)?;
    eprintln!("xtask: all checks passed");
    Ok(())
}

/// stein-io's modules without system calls. Miri stops the whole run at the first test that
/// makes one it does not know, so only these are named.
const MIRI_IO: [&str; 4] = [
    "buf::tests::",
    "msg::tests::",
    "driver::table::",
    "queue::hold::",
];

/// The tests of raw memory under Miri, stein-arena's and what is pure of stein-io's.
fn miri(root: &Path) -> Result<(), XtaskError> {
    if !installed(root, "miri") {
        eprintln!("xtask: miri skipped, it is not installed");
        return Ok(());
    }
    let test = ["miri", "test", "--all-features", "-p"];
    cargo(
        root,
        "miri stein-arena",
        &[&test[..], &["stein-arena"]].concat(),
        None,
    )?;
    let lib = [&test[..], &["stein-io", "--lib", "--"], &MIRI_IO].concat();
    cargo(root, "miri stein-io", &lib, None)?;
    let pure = [&test[..], &["stein-io", "--test", "miri_pure"]].concat();
    cargo(root, "miri stein-io miri_pure", &pure, None)
}

/// Harnesses at once. Each solver takes up to a few gigabytes.
const KANI_JOBS: &str = "4";

/// The proofs of `package`. Nothing else compiles them, so they break unseen otherwise. Some
/// stub the system calls they reach.
fn kani(root: &Path, package: &str) -> Result<(), XtaskError> {
    if !installed(root, "kani") {
        eprintln!("xtask: kani skipped, it is not installed");
        return Ok(());
    }
    let step = &format!("kani {package}");
    eprintln!("xtask: {step}");
    let args = ["kani", "-p", package, "--all-features", "-Z", "stubbing"];
    let mut child = Command::new(cargo_bin())
        .args(args)
        .args(["--output-format", "terse", "-j", KANI_JOBS])
        .current_dir(root)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| XtaskError::Spawn(step.into(), e))?;
    let mut unreached = false;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            unreached |= has_unreached_cover(&line);
            println!("{line}");
        }
    }
    let status = child
        .wait()
        .map_err(|e| XtaskError::Spawn(step.into(), e))?;
    match (status.success(), unreached) {
        (true, false) => Ok(()),
        (true, true) => Err(XtaskError::Unreached(step.into())),
        (false, _) => Err(XtaskError::Failed(step.into())),
    }
}

/// Whether Kani's summary line reports a cover it could not reach, as in
/// `** 1 of 2 cover properties satisfied`. Kani itself calls that a success.
fn has_unreached_cover(line: &str) -> bool {
    let Some(counts) = line
        .trim()
        .strip_prefix("** ")
        .and_then(|rest| rest.split_once(" cover properties satisfied"))
    else {
        return false;
    };
    match counts.0.split_once(" of ") {
        Some((reached, all)) => reached != all,
        None => true,
    }
}

/// Modules and configs of `crates/stein-io/tla`, cheapest first.
const MODELS: [(&str, &str); 7] = [
    ("MCDriverLifecycleQuarantine", "MCDriverLifecycleQuarantine"),
    ("MCDriverLifecycleOpen", "MCDriverLifecycleOpen"),
    ("MCDriverLifecycle", "MCDriverLifecycle"),
    ("MCRingChain", "MCRingChain"),
    ("MCRingChain3", "MCRingChain3"),
    ("MCRingChain3", "MCRingChain3Long"),
    ("MCDriverLifecycleMulti", "MCDriverLifecycleMulti"),
];

/// The invariants of the TLA+ models. Their liveness takes far longer and is run by hand, see
/// the README next to them. One at a time, as TLC takes every core.
fn models(root: &Path) -> Result<(), XtaskError> {
    // TLC fails its help too, so only a missing one does not start.
    if Command::new("tlc").arg("-h").output().is_err() {
        eprintln!("xtask: models skipped, tlc is not installed");
        return Ok(());
    }
    let specs = root.join("crates/stein-io/tla");
    let out = root.join("target/tlc");
    fs::create_dir_all(&out).map_err(|e| XtaskError::Write(out.clone(), e))?;
    let out = fs::canonicalize(&out).map_err(|e| XtaskError::Read(out.clone(), e))?;
    for (module, config) in MODELS {
        let step = format!("tlc {config}");
        eprintln!("xtask: {step}");
        let source = specs.join(config).with_extension("cfg");
        let text = fs::read_to_string(&source).map_err(|e| XtaskError::Read(source, e))?;
        let safety = out.join(config).with_extension("cfg");
        fs::write(&safety, safety_only(&text)).map_err(|e| XtaskError::Write(safety.clone(), e))?;
        let ran = Command::new("tlc")
            .arg("-config")
            .arg(&safety)
            .arg("-metadir")
            .arg(out.join(config))
            .args(["-workers", "auto", "-cleanup"])
            .arg(format!("{module}.tla"))
            .current_dir(&specs)
            .output()
            .map_err(|e| XtaskError::Spawn(step.clone(), e))?;
        let said = String::from_utf8_lossy(&ran.stdout);
        if !ran.status.success() {
            println!("{said}");
            return Err(XtaskError::Failed(step));
        }
        if let Some(count) = said.lines().rfind(|line| line.contains("distinct states")) {
            println!("{count}");
        }
    }
    Ok(())
}

/// A TLC config without its `PROPERTIES` block, which ends at the first line not indented.
fn safety_only(config: &str) -> String {
    let mut skipping = false;
    let mut kept = String::with_capacity(config.len());
    for line in config.lines() {
        skipping = line == "PROPERTIES" || (skipping && line.starts_with(' '));
        if !skipping {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// A target with no standard library, so a `std` that slips into a no_std build fails to build.
const NO_STD_TARGET: &str = "thumbv7em-none-eabihf";

/// stein-json without default features, and with `alloc` alone, for [`NO_STD_TARGET`].
fn no_std(root: &Path) -> Result<(), XtaskError> {
    if !target_installed(root, NO_STD_TARGET) {
        eprintln!("xtask: no_std build skipped, the {NO_STD_TARGET} target is not installed");
        return Ok(());
    }
    let base = ["build", "-p", "stein-json", "--target", NO_STD_TARGET];
    cargo(
        root,
        "no_std build",
        &[&base[..], &["--no-default-features"]].concat(),
        None,
    )?;
    let alloc = ["--no-default-features", "--features", "alloc"];
    cargo(
        root,
        "no_std alloc build",
        &[&base[..], &alloc].concat(),
        None,
    )
}

/// Whether the toolchain cargo runs with has the standard library for `target`.
fn target_installed(root: &Path, target: &str) -> bool {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut c = Command::new(rustc);
    c.args(["--print", "target-libdir", "--target", target])
        .current_dir(root);
    c.output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|dir| Path::new(dir.trim()).is_dir())
}

/// The cargo that runs this, so a toolchain override holds for every step.
fn cargo_bin() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

fn cargo(
    root: &Path,
    step: &str,
    args: &[&str],
    env: Option<(&str, &str)>,
) -> Result<(), XtaskError> {
    eprintln!("xtask: {step}");
    let mut c = Command::new(cargo_bin());
    c.args(args).current_dir(root);
    if let Some((k, v)) = env {
        c.env(k, v);
    }
    let status = c.status().map_err(|e| XtaskError::Spawn(step.into(), e))?;
    match status.success() {
        true => Ok(()),
        false => Err(XtaskError::Failed(step.into())),
    }
}

/// Whether `cargo <sub>` is installed.
fn installed(root: &Path, sub: &str) -> bool {
    let mut c = Command::new(cargo_bin());
    c.args([sub, "--version"]).current_dir(root);
    c.output().is_ok_and(|o| o.status.success())
}

/// Whether a comment may hold `character`, ASCII or an arrow, line or shape of a diagram.
fn allowed(character: char) -> bool {
    matches!(character, '\0'..='\x7f' | '\u{2190}'..='\u{21ff}' | '\u{2500}'..='\u{25ff}')
}

/// Comment lines with a character that is not [`allowed`] in the sources and manifests
/// under `dir`, as `path:line`. Test data in strings may be any UTF-8. Links are not
/// followed, one to a parent would never end.
fn ascii(root: &Path, dir: &Path, bad: &mut Vec<String>) -> Result<(), XtaskError> {
    let entries = fs::read_dir(dir).map_err(|e| XtaskError::Read(dir.into(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| XtaskError::Read(dir.into(), e))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| XtaskError::Read(path.clone(), e))?;
        if kind.is_symlink() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if kind.is_dir() {
            let skip = name.starts_with('.')
                || ["target", "corpus", "artifacts", "coverage"].contains(&name);
            if !skip {
                ascii(root, &path, bad)?;
            }
            continue;
        }
        let mark = match path.extension().and_then(|e| e.to_str()) {
            Some("rs") => "//",
            Some("toml" | "nix") => "#",
            _ => continue,
        };
        let text = fs::read_to_string(&path).map_err(|e| XtaskError::Read(path.clone(), e))?;
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with(mark) && !line.chars().all(allowed) {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                bad.push(format!("{}:{}", rel.display(), n + 1));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{allowed, ascii, has_unreached_cover, safety_only};

    #[test]
    fn a_cover_that_was_not_reached_is_seen() {
        for (line, unreached) in [
            (" ** 2 of 2 cover properties satisfied", false),
            (" ** 1 of 2 cover properties satisfied", true),
            (" ** 0 of 1 cover properties satisfied", true),
            (" ** 0 of 12 failed (3 unreachable)", false),
            ("VERIFICATION:- SUCCESSFUL", false),
        ] {
            assert_eq!(has_unreached_cover(line), unreached, "{line}");
        }
        // With the rest of the line changed, the counts still decide.
        let worded = " ** 1 of 2 cover properties satisfied (1 unreachable)";
        assert!(has_unreached_cover(worded));
    }

    #[test]
    fn only_the_properties_leave_a_config() {
        let config = "SPECIFICATION Spec\n\nINVARIANTS\n    TypeOk\n\nPROPERTIES\n    Ends\n    \
                      Drains\n\nCHECK_DEADLOCK TRUE\n";
        let safety = "SPECIFICATION Spec\n\nINVARIANTS\n    TypeOk\n\n\nCHECK_DEADLOCK TRUE\n";
        assert_eq!(safety_only(config), safety);
        assert_eq!(safety_only(safety), safety);
    }

    #[test]
    fn diagrams_pass_and_other_characters_do_not() {
        assert!(
            "//! frame \u{2500}\u{25ba} 1/2 \u{2192} 1/4"
                .chars()
                .all(allowed)
        );
        for refused in [
            '\u{2014}',
            '\u{2013}',
            '\u{2019}',
            '\u{2026}',
            '\u{e9}',
            '\u{1f600}',
        ] {
            assert!(!allowed(refused), "{refused:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_parent_is_not_followed() {
        let root = std::env::temp_dir().join(format!("xtask-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).expect("dir");
        std::os::unix::fs::symlink(&root, root.join("again")).expect("link");
        std::fs::write(root.join("a.rs"), "// plain\n// caf\u{e9}\n").expect("file");
        let mut bad = Vec::new();
        let walked = ascii(&root, &root, &mut bad);
        std::fs::remove_dir_all(&root).expect("clean up");
        walked.expect("walk");
        assert_eq!(bad, ["a.rs:2"]);
    }
}
