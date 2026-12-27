//! Directional compatibility of canonical contract snapshots. Findings describe a head server
//! serving base clients. Callers decide which severities, if any, should block a deployment.

mod shape;
mod snapshot;

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use self::{
    Severity::{Breaking, Safe, Warning},
    snapshot::{Binding, Cursor, Operation},
};

/// Ordered most severe first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Breaking,
    Warning,
    Safe,
}

/// One change, identified by a rule code and a location within the operation.
#[derive(Debug, Serialize)]
pub struct Finding {
    /// Original path segments. Empty for plan-wide HTTP metadata.
    pub operation: Vec<String>,
    pub path: String,
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub breaking: usize,
    pub warning: usize,
    pub safe: usize,
}

/// Both hashes use [crate::OperationManifest::contract_hash], even for HTTP snapshots.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractDiff {
    pub base_hash: String,
    pub head_hash: String,
    pub summary: Summary,
    pub findings: Vec<Finding>,
}

/// A malformed base or head snapshot.
#[derive(Debug)]
pub struct InvalidSnapshot(String);

impl std::fmt::Display for InvalidSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidSnapshot {}

/// Compare [crate::OperationManifest::canonical_contract] or HTTP snapshots. Returns an
/// error identifying the invalid side if either snapshot cannot be decoded.
pub fn diff_contracts(base: &str, head: &str) -> Result<ContractDiff, InvalidSnapshot> {
    let parse_json = |side: &str, text: &str| {
        serde_json::from_str(text).map_err(|e| InvalidSnapshot(format!("invalid {side} JSON: {e}")))
    };
    let base = parse_json("base", base)?;
    let base = snapshot::parse(&base)
        .map_err(|e| InvalidSnapshot(format!("invalid base contract: {e}")))?;
    let head = parse_json("head", head)?;
    let head = snapshot::parse(&head)
        .map_err(|e| InvalidSnapshot(format!("invalid head contract: {e}")))?;

    let mut out = Findings::default();
    out.http(base.http.as_ref(), head.http.as_ref());
    for (path, old, new) in pairs(&base.operations, &head.operations) {
        out.operation = path;
        match (old, new) {
            (Some(a), Some(b)) if a != b => out.compare_operation(a, b),
            (Some(_), None) => out.push(
                Breaking,
                "OperationRemoved",
                "operation",
                "operation removed",
            ),
            (None, Some(_)) => out.push(Safe, "OperationAdded", "operation", "operation added"),
            _ => {}
        }
    }
    let mut findings = out.list;
    findings.sort_by(|a, b| (&a.operation, a.severity).cmp(&(&b.operation, b.severity)));
    let mut summary = Summary::default();
    for finding in &findings {
        match finding.severity {
            Breaking => summary.breaking += 1,
            Warning => summary.warning += 1,
            Safe => summary.safe += 1,
        }
    }
    Ok(ContractDiff {
        base_hash: base.hash,
        head_hash: head.hash,
        summary,
        findings,
    })
}

fn pairs<'a, K: Ord, V>(
    old: &'a BTreeMap<K, V>,
    new: &'a BTreeMap<K, V>,
) -> impl Iterator<Item = (&'a K, Option<&'a V>, Option<&'a V>)> {
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .map(|key| (key, old.get(key), new.get(key)))
}

#[derive(Default)]
struct Findings<'a> {
    operation: &'a [String],
    list: Vec<Finding>,
}

enum Scope {
    Procedure,
    FileRoute,
}

impl Findings<'_> {
    fn push(
        &mut self,
        severity: Severity,
        code: &'static str,
        path: &str,
        message: impl Into<String>,
    ) {
        self.list.push(Finding {
            operation: self.operation.to_vec(),
            path: path.into(),
            severity,
            code,
            message: message.into(),
        });
    }

    fn changed(&mut self, code: &'static str, path: &str, old: &str, new: &str) {
        if old != new {
            self.push(Breaking, code, path, format!("{old} to {new}"));
        }
    }

    fn compare_operation(&mut self, old: &Operation<'_>, new: &Operation<'_>) {
        self.changed("OperationKindChanged", "kind", old.kind, new.kind);
        if old.resumable != new.resumable {
            let (severity, code, message) = if new.resumable {
                (Safe, "ResumableAdded", "resume positions now accepted")
            } else {
                (
                    Breaking,
                    "ResumableRemoved",
                    "resume positions no longer accepted",
                )
            };
            self.push(severity, code, "resumable", message);
        }
        self.cursor(old.cursor.as_ref(), new.cursor.as_ref());
        for (key, a, b) in pairs(&old.context, &new.context) {
            let path = format!("context.{key}");
            self.requirement(&path, Scope::Procedure, a.map(|c| c.0), b.map(|c| c.0));
            if let (Some((_, before)), Some((_, after))) = (a, b)
                && before != after
            {
                let message = "context provider and cache identity requirements changed";
                self.push(Breaking, "ContextSensitivityChanged", &path, message);
            }
        }
        shape::compare(self, old, new);
    }

    fn cursor(&mut self, old: Option<&Cursor>, new: Option<&Cursor>) {
        let (a, b) = match (old, new) {
            (Some(a), Some(b)) => (a, b),
            (Some(_), None) => {
                return self.push(Breaking, "CursorRemoved", "cursor", "pagination removed");
            }
            (None, Some(_)) => return self.push(Safe, "CursorAdded", "cursor", "pagination added"),
            (None, None) => return,
        };
        let mut changed = |severity, path: &str, message: String| {
            self.push(severity, "CursorChanged", path, message)
        };
        if a.field != b.field || a.next != b.next {
            let message = format!(
                "{} -> {:?} changed to {} -> {:?}",
                a.field, a.next, b.field, b.next
            );
            changed(Breaking, "cursor", message);
        }
        if a.previous != b.previous {
            let (severity, message) = match (&a.previous, &b.previous) {
                (None, _) => (Safe, "previous cursor path added"),
                (_, None) => (Breaking, "previous cursor path removed"),
                _ => (Breaking, "previous cursor path changed"),
            };
            changed(severity, "cursor.previous", message.into());
        }
        if a.initial != b.initial {
            // A required first cursor is still accepted after relaxing the initial value.
            let safe = a.initial == "required" || (a.initial == "omit" && b.initial == "null");
            let severity = if safe { Safe } else { Breaking };
            let message = format!("{} to {}", a.initial, b.initial);
            changed(severity, "cursor.initial", message);
        }
        if a.next_optional != b.next_optional {
            let severity = if b.next_optional { Breaking } else { Safe };
            let message = format!("next cursor optionality changed to {}", b.next_optional);
            changed(severity, "cursor.nextOptional", message);
        }
    }

    fn http(
        &mut self,
        old: Option<&BTreeMap<String, Binding>>,
        new: Option<&BTreeMap<String, Binding>>,
    ) {
        let (Some(old), Some(new)) = (old, new) else {
            if old.is_some() != new.is_some() {
                let message = "only one snapshot includes HTTP bindings";
                self.push(Warning, "HttpMetadataChanged", "http", message);
            }
            return;
        };
        for (key, a, b) in pairs(old, new) {
            let path = format!("http.{key}");
            if let (Some(a), Some(b)) = (a, b) {
                self.changed("HttpHeaderChanged", &path, &a.header, &b.header);
                self.changed("HttpSchemeChanged", &path, &a.scheme, &b.scheme);
                if a.sensitive != b.sensitive {
                    let message = "HTTP binding sensitivity changed";
                    self.push(Breaking, "HttpSensitivityChanged", &path, message);
                }
            }
            // Procedure requirements are compared per operation. File routes can also use
            // those keys, so check their requirements independently of route_only.
            let route = |b: &Binding| b.route_required.or(b.route_only.then_some(true));
            let (old, new) = (a.and_then(route), b.and_then(route));
            self.requirement(&path, Scope::FileRoute, old, new);
        }
    }

    fn requirement(&mut self, path: &str, scope: Scope, old: Option<bool>, new: Option<bool>) {
        use Scope::{FileRoute, Procedure};
        if old == new {
            return;
        }
        // Both contexts are closed. Only adding or relaxing to an optional key is safe.
        let severity = if new == Some(false) { Safe } else { Breaking };
        let (code, message) = match (scope, old, new) {
            (Procedure, None, Some(true)) => ("ContextAdded", "required context key added"),
            (Procedure, None, Some(false)) => ("ContextAdded", "optional context key added"),
            (Procedure, _, None) => (
                "ContextRemoved",
                "portable calls reject undeclared context keys",
            ),
            (Procedure, _, Some(true)) => ("ContextRequired", "context key became required"),
            (Procedure, _, Some(false)) => ("ContextOptional", "context key became optional"),
            (FileRoute, None, Some(true)) => {
                ("HttpRouteContextAdded", "required file-route key added")
            }
            (FileRoute, None, Some(false)) => {
                ("HttpRouteContextAdded", "optional file-route key added")
            }
            (FileRoute, _, None) => (
                "HttpRouteContextRemoved",
                "file-route binding no longer declared",
            ),
            (FileRoute, _, Some(true)) => {
                ("HttpRouteContextRequired", "file-route key became required")
            }
            (FileRoute, _, Some(false)) => {
                ("HttpRouteContextOptional", "file-route key became optional")
            }
        };
        self.push(severity, code, path, message);
    }
}
