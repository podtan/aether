//! `aether spec-check` — the deploy's re-render guard.
//!
//! A deploy re-pulls an API's OpenAPI spec and, when the file changes,
//! restarts aether so the API's tools are re-rendered from it. Run this
//! BEFORE the swap:
//!
//! ```text
//! aether spec-check --api pdt \
//!     --live     /var/lib/aether/configs/pdt/pdt-openapi.json \
//!     --candidate /tmp/pdt-openapi.pulled.json
//! ```
//!
//! - exit 0 — the candidate renders every operation the live spec renders
//!   (it may add some); or there is no live render yet (a first deploy);
//! - exit 3 — `SPEC SHRINK REFUSED`: the candidate would drop operations or
//!   paths, each named. This command never touches the live file — the swap
//!   that does not happen IS the refusal;
//! - exit 1 — an input could not be read or rendered, or the invocation is
//!   malformed (never a silent pass).
//!
//! `--allow-shrink` turns a refusal into an exit-0 line that still names
//! every loss — an explicit, logged acceptance for a deliberate removal.
//!
//! The verdict carries the API's shape only (method, path, operation id):
//! never a request, a body or a caller.

use aether_config::spec_guard::{compare, SpecSurface};
use clap::{Arg, ArgMatches, Command};
use std::path::Path;

/// An input that could not be read or rendered, or a malformed invocation.
pub const EXIT_INPUT: i32 = 1;
/// The candidate renders less than the live spec. Deliberately not 2: a
/// caller must never read a usage fault as a shrink, nor the reverse.
pub const EXIT_SHRINK: i32 = 3;

/// Entry point once the first word was `spec-check` (argv[0] here).
pub fn main() -> i32 {
    let matches = match command().try_get_matches_from(std::env::args_os().skip(1)) {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return EXIT_INPUT;
        }
    };
    run(&matches)
}

fn command() -> Command {
    Command::new("aether spec-check")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Refuse a spec re-render that shrinks the rendered surface — run before a spec swap + restart")
        .arg(
            Arg::new("api")
                .long("api")
                .value_name("NAME")
                .help("The API's name, for the verdict lines"),
        )
        .arg(
            Arg::new("live")
                .long("live")
                .value_name("FILE")
                .required(true)
                .help("The spec aether currently renders (the spec file in the API's config directory)"),
        )
        .arg(
            Arg::new("candidate")
                .long("candidate")
                .value_name("FILE")
                .required(true)
                .help("The freshly pulled spec"),
        )
        .arg(
            Arg::new("allow-shrink")
                .long("allow-shrink")
                .action(clap::ArgAction::SetTrue)
                .help("Accept the shrink explicitly (exit 0; every loss is still named)"),
        )
}

fn run(matches: &ArgMatches) -> i32 {
    let api = matches
        .get_one::<String>("api")
        .map(String::as_str)
        .unwrap_or("api");
    let live_path = Path::new(matches.get_one::<String>("live").expect("required by clap"));
    let candidate_path = Path::new(
        matches
            .get_one::<String>("candidate")
            .expect("required by clap"),
    );
    let allow = matches.get_flag("allow-shrink");

    // The candidate is judged first: whatever the live render is, a candidate
    // that cannot render would cost the API its whole surface at boot.
    let candidate = match load(candidate_path) {
        Ok(surface) => surface,
        Err(error) => {
            eprintln!(
                "spec-check: {api}: candidate spec unusable ({}): {error}",
                candidate_path.display()
            );
            return EXIT_INPUT;
        }
    };

    let live = match std::fs::read_to_string(live_path) {
        Ok(content) => match SpecSurface::parse(&content) {
            Ok(surface) => Some(surface),
            Err(error) => {
                eprintln!(
                    "spec-check: {api}: live spec unusable ({}): {error}",
                    live_path.display()
                );
                return EXIT_INPUT;
            }
        },
        // No live render yet: a first deploy has nothing to shrink.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "spec-check: {api}: cannot read the live spec ({}): {error}",
                live_path.display()
            );
            return EXIT_INPUT;
        }
    };

    let Some(live) = live else {
        println!(
            "spec-check ok: {api}: no live render at {} yet — the candidate renders {} paths / {} operations",
            live_path.display(),
            candidate.path_count(),
            candidate.operation_count()
        );
        return 0;
    };

    let report = compare(&live, &candidate);
    if !report.is_shrink() {
        println!("spec-check ok: {api}: {} — no shrink", report.counts());
        return 0;
    }

    let verdict = format!(
        "{} — dropping {} operation(s), losing {} path(s)",
        report.counts(),
        report.lost_operations.len(),
        report.lost_paths.len()
    );
    if allow {
        println!("spec-check: {api}: SPEC SHRINK ACCEPTED (--allow-shrink): {verdict}");
        for line in report.lost_lines() {
            println!("  {line}");
        }
        return 0;
    }
    eprintln!("SPEC SHRINK REFUSED: {api}: {verdict}");
    for line in report.lost_lines() {
        eprintln!("  {line}");
    }
    eprintln!(
        "spec-check: the candidate renders less than the live spec. A credential-filtered pull \
         cannot see what the service's own render sees — pull with that credential, or pass \
         --allow-shrink to accept the loss explicitly."
    );
    EXIT_SHRINK
}

fn load(path: &Path) -> Result<SpecSurface, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read the candidate spec: {error}"))?;
    SpecSurface::parse(&content).map_err(|error| error.to_string())
}
