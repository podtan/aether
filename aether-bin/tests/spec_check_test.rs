//! End-to-end regression for `aether spec-check` — the deploy's re-render guard.
//!
//! The defect class pinned here: a deploy re-pulled an API's OpenAPI spec
//! with a credential that is not gated for the API's admin operations, so the
//! pull came back with three operations missing; the smaller file was swapped
//! in and aether restarted "healthy" with three tools gone from the bridge —
//! and nothing said so. The cure refuses the swap before it happens: the
//! candidate is compared against the live render by the key the renderer
//! derives tools from, and every operation it would take away is named.
//!
//! The bridge under test is the real binary (cargo's own contract, see
//! size_contract_test.rs); the specs are files in a scratch directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const AETHER_BIN: &str = env!("CARGO_BIN_EXE_aether");
/// The guard's shrink verdict — never 2, which a caller may read as a usage fault.
const EXIT_SHRINK: i32 = 3;

/// 3 paths · 4 operations: two caller-facing paths (one with GET + POST)
/// and one admin-gated path. `with_admin` drops the gated operation — a
/// credential-filtered pull.
fn spec_json(with_admin: bool) -> String {
    let mut paths = String::from(
        r#""/things/0":{"get":{"operationId":"getThing0"},"post":{"operationId":"updateThing0"}},"/things/1":{"get":{"operationId":"getThing1"}}"#,
    );
    if with_admin {
        paths.push_str(r#","/admin/0":{"post":{"operationId":"adminSync"}}"#);
    }
    format!(r#"{{"openapi":"3.0.0","paths":{{{paths}}}}}"#)
}

/// One directory per call: the tests run in parallel and must never share a
/// spec file name (a neighbour's write would swap the candidate under test).
fn scratch_dir() -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("aether-spec-check-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).expect("write spec");
    path
}

fn spec_check(dir: &Path, live: Option<&Path>, candidate: &Path, extra: &[&str]) -> Output {
    let mut cmd = Command::new(AETHER_BIN);
    cmd.arg("spec-check").arg("--api").arg("demo");
    if let Some(live) = live {
        cmd.arg("--live").arg(live);
    }
    cmd.arg("--candidate").arg(candidate).args(extra);
    cmd.current_dir(dir)
        .output()
        .expect("spawn the aether binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_filtered_pull_is_refused_and_every_lost_operation_is_named() {
    let dir = scratch_dir();
    let live = write(&dir, "live.json", &spec_json(true));
    let filtered = write(&dir, "pulled.json", &spec_json(false));

    let output = spec_check(&dir, Some(&live), &filtered, &[]);

    assert_eq!(
        output.status.code(),
        Some(EXIT_SHRINK),
        "stderr: {}",
        stderr(&output)
    );
    assert!(
        stdout(&output).is_empty(),
        "a refusal writes to stderr only"
    );
    let stderr = stderr(&output);
    let lines = stderr.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "SPEC SHRINK REFUSED: demo: paths 3 -> 2, operations 4 -> 3 — dropping 1 operation(s), losing 1 path(s)");
    assert_eq!(lines[1], "  lost: POST /admin/0 (adminSync)");
    assert!(lines[2].starts_with("spec-check: the candidate renders less than the live spec"));
    assert_eq!(lines.len(), 3);
    // The live file is not the guard's to touch.
    assert_eq!(std::fs::read_to_string(&live).unwrap(), spec_json(true));
}

#[test]
fn an_identical_or_re_keyed_candidate_passes() {
    let dir = scratch_dir();
    let live = write(&dir, "live.json", &spec_json(true));
    let same = write(&dir, "same.json", &spec_json(true));

    let output = spec_check(&dir, Some(&live), &same, &[]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "spec-check ok: demo: paths 3 -> 3, operations 4 -> 4 — no shrink\n"
    );
    assert!(stderr(&output).is_empty());
}

#[test]
fn a_yaml_pull_is_judged_against_a_json_live_render() {
    let dir = scratch_dir();
    let live = write(&dir, "live.json", &spec_json(true));
    let yaml = "openapi: 3.0.0\npaths:\n  /things/0:\n    get:\n      operationId: getThing0\n    post:\n      operationId: updateThing0\n  /things/1:\n    get:\n      operationId: getThing1\n  /admin/0:\n    post:\n      operationId: adminSync\n";
    let pulled = write(&dir, "pulled.yaml", yaml);

    let output = spec_check(&dir, Some(&live), &pulled, &[]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("operations 4 -> 4 — no shrink"));
}

#[test]
fn allow_shrink_accepts_explicitly_and_still_names_the_loss() {
    let dir = scratch_dir();
    let live = write(&dir, "live.json", &spec_json(true));
    let filtered = write(&dir, "pulled.json", &spec_json(false));

    let output = spec_check(&dir, Some(&live), &filtered, &["--allow-shrink"]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "spec-check: demo: SPEC SHRINK ACCEPTED (--allow-shrink): paths 3 -> 2, operations 4 -> 3 — dropping 1 operation(s), losing 1 path(s)\n  lost: POST /admin/0 (adminSync)\n"
    );
}

#[test]
fn an_unrenderable_candidate_is_never_a_silent_pass() {
    let dir = scratch_dir();
    let live = write(&dir, "live.json", &spec_json(true));
    for (name, body) in [
        ("empty.json", ""),
        ("truncated.json", "{\"openapi\""),
        ("no-paths.json", "{\"openapi\":\"3.0.0\"}"),
    ] {
        let pulled = write(&dir, name, body);

        let output = spec_check(&dir, Some(&live), &pulled, &[]);

        assert_eq!(output.status.code(), Some(1), "{name}: {}", stderr(&output));
        assert!(
            stderr(&output).starts_with(&format!(
                "spec-check: demo: candidate spec unusable ({})",
                pulled.display()
            )),
            "{name}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn a_first_deploy_has_nothing_to_shrink() {
    let dir = scratch_dir();
    let pulled = write(&dir, "pulled.json", &spec_json(true));

    let output = spec_check(&dir, Some(&dir.join("absent.json")), &pulled, &[]);

    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "spec-check ok: demo: no live render at {} yet — the candidate renders 3 paths / 4 operations\n",
            dir.join("absent.json").display()
        )
    );
}

#[test]
fn a_usage_fault_is_not_a_shrink() {
    let dir = scratch_dir();
    let pulled = write(&dir, "pulled.json", &spec_json(false));

    // --live is required: the invocation is malformed, not a shrink verdict.
    let output = spec_check(&dir, None, &pulled, &[]);

    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
    assert!(
        !stderr(&output).contains("SPEC SHRINK"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_servers_own_argument_tree_is_untouched() {
    let output = Command::new(AETHER_BIN)
        .arg("--version")
        .output()
        .expect("spawn");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output).trim(),
        format!("aether {}", env!("CARGO_PKG_VERSION"))
    );
}
