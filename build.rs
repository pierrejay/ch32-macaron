use std::{env, fs, path::PathBuf};

fn main() {
    configuration();
    console_build_fields();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy("memory.x", out.join("memory.x")).unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-link-arg=--relax-gp");
    println!(
        "cargo:rustc-link-arg=-Map={}",
        out.join("macaron-embassy.map").display()
    );
    println!("cargo:rerun-if-changed=memory.x");
}

// One board, then the ports this build drives. Two ports make a switch (its address table,
// modes and console family), one a bridge. The termination relay is served when the board has
// one and the build drives T1S.
fn configuration() {
    let on = |feature: &str| env::var_os(format!("CARGO_FEATURE_{feature}")).is_some();
    let boards = [
        "BOARD_T1S_T1L_WCU6",
        "BOARD_DEVKIT_VCT6",
        "BOARD_T1S_10BASE_T_WCU6",
    ];
    assert!(
        boards.iter().filter(|b| on(b)).count() == 1,
        "select one board: board-t1s-t1l-wcu6, board-devkit-vct6 or board-t1s-10base-t-wcu6"
    );
    let ports = ["T1L", "T1S", "10BASE_T"].iter().filter(|p| on(p)).count();
    assert!(
        (1..=2).contains(&ports),
        "select one port (a bridge) or two (a switch) among t1l, t1s, 10base-t"
    );
    assert!(
        !(on("T1L") && on("10BASE_T")),
        "t1l and 10base-t both use the MAC: choose one"
    );
    println!("cargo::rustc-check-cfg=cfg(switching, term_relay)");
    if ports == 2 {
        println!("cargo::rustc-cfg=switching");
    }
    if on("T1S") && on("TERM_RELAY") {
        println!("cargo::rustc-cfg=term_relay");
    }
}

// Revision, date and dirty flag reported by the console, read from git. Outside a git clone (a
// source archive has no `.git`) they are all zeros and marked modified, which spenetctl shows as
// unknown. Inside a clone, a git failure stops the build rather than invent them.
fn console_build_fields() {
    use std::process::Command;
    let inputs = ["src", "vendor", "Cargo.toml", "Cargo.lock", "memory.x"];
    if !std::path::Path::new(".git").exists() {
        for (key, value) in [
            ("REVISION", "0000000000000000000000000000000000000000"),
            ("DATE", "0000-00-00"),
            ("TIME", "00:00:00"),
            ("DIRTY", "1"),
        ] {
            println!("cargo:rustc-env=MACARON_ADMIN_{key}={value}");
        }
        for input in inputs {
            println!("cargo:rerun-if-changed={input}");
        }
        return;
    }
    let run = |args: &[&str]| {
        let result = Command::new("git")
            .args(args)
            .output()
            .expect("admin build needs git source provenance");
        assert!(result.status.success(), "admin git provenance failed");
        String::from_utf8(result.stdout).expect("admin provenance UTF8")
    };
    let revision = run(&["rev-parse", "HEAD"]);
    let date = run(&["show", "-s", "--format=%cs", "HEAD"]);
    let iso = run(&["show", "-s", "--format=%cI", "HEAD"]);
    let revision = revision.trim();
    let date = date.trim();
    let iso = iso.trim();
    assert!(revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(date.len() == 10 && iso.len() >= 19 && &iso[..10] == date);
    let dirty = !run(&["status", "--porcelain", "--untracked-files=normal"]).is_empty();
    for (key, value) in [
        ("REVISION", revision),
        ("DATE", date),
        ("TIME", &iso[11..19]),
        ("DIRTY", if dirty { "1" } else { "0" }),
    ] {
        println!("cargo:rustc-env=MACARON_ADMIN_{key}={value}");
    }
    // This checkout's HEAD: in a worktree `.git` is a file and HEAD lives in its own git dir.
    println!(
        "cargo:rerun-if-changed={}/HEAD",
        run(&["rev-parse", "--git-dir"]).trim()
    );
    // On a branch, a commit moves its ref: a loose file under refs/heads (Cargo scans the whole
    // directory), a line of packed-refs, or a reftable table. Only existing paths: Cargo reruns
    // for a missing one.
    let common = run(&["rev-parse", "--git-common-dir"]);
    for path in ["refs/heads", "packed-refs", "reftable"] {
        let path = format!("{}/{path}", common.trim());
        if std::path::Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    // Every input of the image, so the dirty mark follows a change to any of them.
    for input in inputs {
        println!("cargo:rerun-if-changed={input}");
    }
}
