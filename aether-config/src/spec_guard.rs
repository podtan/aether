//! Spec shrink guard — the re-render's refusal.
//!
//! Every aether restart re-renders each API from the spec file that sits next
//! to its `config.yaml`: one tool per operation. A re-pull of that spec can
//! come back SMALLER than the render that is live — a credential-filtered pull
//! omits every operation its credential is not gated for — and the smaller
//! spec silently drops tools from the bridge on the next restart. The bridge
//! is then "healthy" with three operations missing, and nothing says so.
//!
//! The guard compares a candidate spec against the live one by the SAME key
//! the renderer derives tools from ([`crate::openapi::operation_key`]) and
//! names every operation the candidate would take away. A candidate that
//! cannot be rendered is refused too: at boot it would cost the API its whole
//! surface, the largest shrink of all.

use crate::openapi::{is_operation_method, operation_key, OpenApiProcessor};
use aether_core::{AetherError, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Every operation a spec renders, keyed exactly as the renderer keys tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecSurface {
    /// operation key -> (METHOD, path)
    operations: BTreeMap<String, (String, String)>,
    paths: BTreeSet<String>,
}

/// An operation the candidate spec no longer carries.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LostOperation {
    /// The renderer's tool key (`operationId`, or `{method}_{path}`).
    pub key: String,
    pub method: String,
    pub path: String,
}

/// The comparison of a candidate spec against the live one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrinkReport {
    pub live_paths: usize,
    pub candidate_paths: usize,
    pub live_operations: usize,
    pub candidate_operations: usize,
    /// Live paths absent from the candidate.
    pub lost_paths: Vec<String>,
    /// Live operations absent from the candidate, sorted by (method, path).
    pub lost_operations: Vec<LostOperation>,
}

impl SpecSurface {
    /// Parse a spec document into its rendered surface. JSON when it opens
    /// with `{`, YAML otherwise — the loader's own rule. Validates like the
    /// renderer (an OpenAPI/Swagger object with a `paths` member) and logs
    /// nothing: callers turn the result into their own report.
    pub fn parse(content: &str) -> Result<Self> {
        let spec: Value = if content.trim_start().starts_with('{') {
            serde_json::from_str(content).map_err(|e| {
                AetherError::Configuration(format!("Failed to parse OpenAPI JSON: {}", e))
            })?
        } else {
            serde_yaml::from_str(content).map_err(|e| {
                AetherError::Configuration(format!("Failed to parse OpenAPI YAML: {}", e))
            })?
        };
        OpenApiProcessor::from_spec(spec.clone()).validate()?;
        Ok(Self::from_spec(&spec))
    }

    /// The surface of an already-parsed spec document.
    pub fn from_spec(spec: &Value) -> Self {
        let mut surface = SpecSurface {
            operations: BTreeMap::new(),
            paths: BTreeSet::new(),
        };
        let Some(paths) = spec.get("paths").and_then(|p| p.as_object()) else {
            return surface;
        };
        for (path, path_item) in paths {
            surface.paths.insert(path.clone());
            let Some(path_obj) = path_item.as_object() else {
                continue;
            };
            for (method, operation) in path_obj {
                if !is_operation_method(method) {
                    continue;
                }
                if let Some(op_obj) = operation.as_object() {
                    // The renderer keys tools by this value: two operations
                    // sharing a key render ONE tool, so the first wins here.
                    surface
                        .operations
                        .entry(operation_key(op_obj, method, path))
                        .or_insert_with(|| (method.to_uppercase(), path.clone()));
                }
            }
        }
        surface
    }

    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    pub fn operation_count(&self) -> usize {
        self.operations.len()
    }
}

/// Compare a candidate against the live render. A SHRINK is any live
/// operation or live path the candidate no longer carries; a candidate that
/// merely adds operations is not a shrink.
pub fn compare(live: &SpecSurface, candidate: &SpecSurface) -> ShrinkReport {
    let lost_paths = live
        .paths
        .difference(&candidate.paths)
        .cloned()
        .collect::<Vec<_>>();
    let mut lost_operations = live
        .operations
        .iter()
        .filter(|(key, _)| !candidate.operations.contains_key(*key))
        .map(|(key, (method, path))| LostOperation {
            key: key.clone(),
            method: method.clone(),
            path: path.clone(),
        })
        .collect::<Vec<_>>();
    // Path order: an operator reads the API tree, not the alphabet of keys.
    lost_operations.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));
    ShrinkReport {
        live_paths: live.path_count(),
        candidate_paths: candidate.path_count(),
        live_operations: live.operation_count(),
        candidate_operations: candidate.operation_count(),
        lost_paths,
        lost_operations,
    }
}

impl ShrinkReport {
    pub fn is_shrink(&self) -> bool {
        !self.lost_paths.is_empty() || !self.lost_operations.is_empty()
    }

    /// The counts, in one stable form shared by every verdict line.
    pub fn counts(&self) -> String {
        format!(
            "paths {} -> {}, operations {} -> {}",
            self.live_paths, self.candidate_paths, self.live_operations, self.candidate_operations
        )
    }

    /// One line per loss: `lost: GET /things/{id} (getThing)`. A path gets
    /// its own line only when it vanished WITHOUT taking a renderable
    /// operation with it (two operations sharing a key render one tool) — a
    /// path already named by a lost operation is not repeated.
    /// Carries the API's shape only — never a request, a body or a caller.
    pub fn lost_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.lost_operations.len() + self.lost_paths.len());
        for lost in &self.lost_operations {
            lines.push(format!(
                "lost: {} {} ({})",
                lost.method, lost.path, lost.key
            ));
        }
        for path in self
            .lost_paths
            .iter()
            .filter(|path| self.lost_operations.iter().all(|lost| &lost.path != *path))
        {
            lines.push(format!("lost path: {}", path));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The live shape of the field specimen, with neutral names: 43
    /// paths · 56 operations — 40 caller-facing paths (the first 13 also
    /// carry a POST) plus `admin` admin-gated paths; `extra` appends
    /// caller-facing GET-only paths.
    fn spec(admin: usize, extra: usize) -> Value {
        let mut paths = serde_json::Map::new();
        for i in 0..(40 + extra) {
            let mut item = json!({"get": {"operationId": format!("getThing{i}")}});
            if i < 13 {
                item["post"] = json!({"operationId": format!("updateThing{i}")});
            }
            paths.insert(format!("/things/{i}"), item);
        }
        for (i, op) in ["adminHealth", "adminSync", "adminAccess"]
            .iter()
            .take(admin)
            .enumerate()
        {
            paths.insert(format!("/admin/{i}"), json!({"post": {"operationId": op}}));
        }
        json!({"openapi": "3.0.0", "paths": paths})
    }

    fn surface(v: &Value) -> SpecSurface {
        SpecSurface::from_spec(v)
    }

    #[test]
    fn a_credential_filtered_pull_is_a_shrink_that_names_the_lost_operations() {
        let live = surface(&spec(3, 0));
        let filtered = surface(&spec(0, 0));
        assert_eq!((live.path_count(), live.operation_count()), (43, 56));

        let report = compare(&live, &filtered);

        assert!(report.is_shrink());
        assert_eq!(report.counts(), "paths 43 -> 40, operations 56 -> 53");
        assert_eq!(
            report.lost_lines(),
            vec![
                "lost: POST /admin/0 (adminHealth)",
                "lost: POST /admin/1 (adminSync)",
                "lost: POST /admin/2 (adminAccess)",
            ]
        );
        assert_eq!(report.lost_paths, vec!["/admin/0", "/admin/1", "/admin/2"]);
    }

    #[test]
    fn an_identical_or_grown_candidate_is_not_a_shrink() {
        let live = surface(&spec(3, 0));
        let same = compare(&live, &surface(&spec(3, 0)));
        assert!(!same.is_shrink());
        assert!(same.lost_lines().is_empty());

        let grown = compare(&live, &surface(&spec(3, 1)));
        assert!(!grown.is_shrink());
        assert_eq!(grown.counts(), "paths 43 -> 44, operations 56 -> 57");
    }

    #[test]
    fn equal_counts_do_not_hide_a_lost_operation() {
        let live = surface(&spec(3, 0));
        // One gated operation gone, one caller-facing path added: 43 -> 43,
        // 56 -> 56. A count-only comparison passes this; the set comparison
        // does not.
        let swapped = compare(&live, &surface(&spec(2, 1)));
        assert_eq!(swapped.counts(), "paths 43 -> 43, operations 56 -> 56");
        assert!(swapped.is_shrink());
        assert_eq!(
            swapped.lost_lines(),
            vec!["lost: POST /admin/2 (adminAccess)"]
        );
    }

    #[test]
    fn a_path_lost_behind_a_shared_key_is_still_named() {
        // Two operations render ONE tool when they share an operationId. If
        // the candidate keeps the key but drops one of its paths, no tool is
        // lost — the path still is, and the guard says so instead of passing
        // silently.
        let live = json!({"openapi": "3.0.0", "paths": {
            "/a": {"get": {"operationId": "shared"}},
            "/b": {"get": {"operationId": "shared"}}
        }});
        let candidate = json!({"openapi": "3.0.0", "paths": {
            "/b": {"get": {"operationId": "shared"}}
        }});
        let report = compare(&surface(&live), &surface(&candidate));
        assert!(report.lost_operations.is_empty());
        assert!(report.is_shrink());
        assert_eq!(report.lost_lines(), vec!["lost path: /a"]);
    }

    #[test]
    fn the_guard_walks_the_same_operations_as_the_renderer() {
        let live = json!({"openapi": "3.0.0", "paths": {
            "/a": {"get": {"operationId": "a"}, "x-extension": true, "parameters": []},
            "/b": {"post": {}},
            "/c": {"trace": {"operationId": "notAnOperation"}}
        }});
        let parsed = SpecSurface::parse(&live.to_string()).expect("parses");
        assert_eq!(parsed.operation_count(), 2);
        assert_eq!(parsed.path_count(), 3);
        assert_eq!(
            parsed.operations.keys().cloned().collect::<Vec<_>>(),
            // The renderer's fallback key, byte for byte: "/b" -> "_b".
            vec!["a", "post__b"]
        );
        // A candidate that drops the un-keyed operation still names it by the
        // renderer's fallback key.
        let candidate =
            json!({"openapi": "3.0.0", "paths": {"/a": {"get": {"operationId": "a"}}, "/c": {}}});
        let report = compare(&parsed, &surface(&candidate));
        assert_eq!(report.lost_lines(), vec!["lost: POST /b (post__b)"]);
    }

    #[test]
    fn json_and_yaml_documents_render_the_same_surface() {
        let as_json = r#"{"openapi":"3.0.0","paths":{"/x":{"get":{"operationId":"getX"}}}}"#;
        let as_yaml = "openapi: 3.0.0\npaths:\n  /x:\n    get:\n      operationId: getX\n";
        assert_eq!(
            SpecSurface::parse(as_json).unwrap(),
            SpecSurface::parse(as_yaml).unwrap()
        );
    }

    #[test]
    fn a_spec_that_cannot_render_is_an_error_never_an_empty_surface() {
        for bad in [
            "",
            "not a spec",
            r#"{"openapi":"3.0.0"}"#,
            r#"{"paths":{}}"#,
        ] {
            assert!(
                SpecSurface::parse(bad).is_err(),
                "{bad:?} must be refused, not rendered as zero operations"
            );
        }
    }
}
