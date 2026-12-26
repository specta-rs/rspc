use std::{borrow::Cow, collections::BTreeMap};

use rspc::{
    ContextArg, Failure,
    typescript::{Phase, Resolved, resolve_serde_types},
};
use rspc_http::{HttpContext, HttpMapping, HttpScheme};
use rspc_procedure::ContextEntry;
use serde_json::{Map, Value, json};
use specta::{Type, Types, datatype::DataType};
use specta_typescript::{Error, Exporter};

struct File {
    kind: &'static str,
    path: &'static str,
    max_bytes: u64,
    context: Vec<ContextEntry>,
    fields: Vec<(&'static str, DataType)>,
}

fn context_entries_of<H: ContextArg>() -> Vec<ContextEntry> {
    let mut entries = Vec::new();
    H::entries(&mut entries);
    entries
}

/// Collect standalone HTTP transfers for a separate TypeScript module.
/// Only public wire types, byte budgets, and declared context keys are exported.
#[derive(Default)]
pub struct FileBindings {
    types: Types,
    entries: BTreeMap<&'static str, File>,
}

impl FileBindings {
    #[cfg(feature = "upload")]
    pub fn upload<I: Type, O: Type, E: Type, H: ContextArg, X: Failure>(
        mut self,
        name: &'static str,
        op: &crate::upload::Operation<I, O, E, H, X>,
    ) -> Self {
        let fields = vec![
            ("input", I::definition(&mut self.types)),
            ("output", O::definition(&mut self.types)),
            ("error", E::definition(&mut self.types)),
            ("middlewareError", X::Public::definition(&mut self.types)),
        ];
        self.add(
            name,
            File {
                kind: "upload",
                path: op.path,
                max_bytes: op.config.file_bytes as u64,
                context: context_entries_of::<H>(),
                fields,
            },
        )
    }

    #[cfg(feature = "download")]
    pub fn download<I: Type, E: Type, M: Failure, H: ContextArg>(
        mut self,
        name: &'static str,
        op: &crate::download::Operation<I, E, M, H>,
    ) -> Self {
        let fields = vec![
            ("input", I::definition(&mut self.types)),
            ("error", E::definition(&mut self.types)),
            ("middlewareError", M::Public::definition(&mut self.types)),
        ];
        self.add(
            name,
            File {
                kind: "download",
                path: op.path,
                max_bytes: op.limits.max_bytes,
                context: context_entries_of::<H>(),
                fields,
            },
        )
    }

    /// Return all [`ContextEntry`] declarations collected across registered file operations so they
    /// can be registered on [`HttpContext::include_entries`] for unified validation and CORS setup.
    pub fn context_entries(&self) -> Vec<ContextEntry> {
        self.entries
            .values()
            .flat_map(|file| file.context.iter().cloned())
            .collect()
    }

    fn add(mut self, name: &'static str, file: File) -> Self {
        assert!(
            !name.is_empty() && name != "__proto__" && !self.entries.contains_key(name),
            "invalid or duplicate file operation name"
        );
        assert!(
            !self.entries.values().any(|other| other.path == file.path),
            "duplicate file operation path"
        );
        assert!(
            file.max_bytes < 1 << 53,
            "file limit exceeds Number.MAX_SAFE_INTEGER"
        );
        self.entries.insert(name, file);
        self
    }

    /// Render a module exporting `files` using default HTTP header mapping (valid when no file
    /// operation declares a sensitive [`rspc::CallContext`]).
    pub fn export(self) -> Result<String, Error> {
        let all_entries = self.context_entries();
        let mapping = HttpContext::new()
            .include_entries(&all_entries)
            .build_mapping()
            .map_err(|err| Error::framework("unable to resolve file HTTP context", err))?;
        self.export_with(&mapping)
    }

    /// Render a module exporting `files` with HTTP headers and Bearer schemes resolved from
    /// `mapping`.
    pub fn export_with(self, mapping: &HttpMapping) -> Result<String, Error> {
        let Self { types, mut entries } = self;
        // Validate every declared key exists in `mapping` before rendering.
        for file in entries.values() {
            for entry in &file.context {
                if mapping.binding(entry.spec.key).is_none() {
                    return Err(Error::framework(
                        "file context key missing from HttpMapping",
                        std::io::Error::other(format!(
                            "call context '{}' for file route '{}' is not present in HttpMapping",
                            entry.spec.key, file.path
                        )),
                    ));
                }
            }
        }
        let types = resolve_serde_types(types, |visit| {
            for file in entries.values_mut() {
                for (field, ty) in &mut file.fields {
                    visit(
                        ty,
                        if *field == "input" {
                            Phase::Deserialize
                        } else {
                            Phase::Serialize
                        },
                    );
                }
            }
        })
        .map_err(|e| Error::framework("unable to resolve file wire types", e))?;
        let mapping = mapping.clone();
        Exporter::from(specta_typescript::Typescript::default())
            .framework_runtime(move |mut fw| {
                let mut out = fw.render_types()?.into_owned();
                out += "\nexport const files = {\n";
                for (name, file) in &entries {
                    let File {
                        kind,
                        path,
                        max_bytes,
                        context,
                        fields,
                    } = file;
                    out += &format!(
                        r#"  {}: {{ kind: "{kind}", path: "{path}", maxBytes: {max_bytes}"#,
                        json!(name)
                    );
                    if !context.is_empty() {
                        let mut keys = Map::new();
                        for entry in context {
                            if let Some(binding) = mapping.binding(entry.spec.key) {
                                let mut obj = Map::new();
                                if binding.scheme == HttpScheme::Bearer {
                                    obj.insert("bearer".to_owned(), Value::Bool(true));
                                }
                                obj.insert(
                                    "header".to_owned(),
                                    Value::String(binding.header.clone()),
                                );
                                obj.insert("required".to_owned(), Value::Bool(entry.spec.required));
                                obj.insert("secret".to_owned(), Value::Bool(entry.spec.sensitive));
                                keys.insert(entry.spec.key.to_owned(), Value::Object(obj));
                            }
                        }
                        let mut val = Value::Object(keys);
                        val.sort_all_objects();
                        out += &format!(", context: {val}");
                    }
                    out +=
                        &format!(r#" }} as import("@rspc/client").FileRoute<{{ kind: "{kind}"; "#);
                    for (field, ty) in fields {
                        out += &format!("{field}: {}; ", fw.reference(ty)?);
                    }
                    if !context.is_empty() {
                        out += "context: { ";
                        for entry in context {
                            let optional = if entry.spec.required { "" } else { "?" };
                            let kind = if entry.spec.sensitive {
                                "secret"
                            } else {
                                "public"
                            };
                            out += &format!(r#"{}{optional}: "{kind}"; "#, entry.spec.key);
                        }
                        out += "}; ";
                    }
                    out += "}>,\n";
                }
                out += "} as const;";
                Ok(Cow::Owned(out))
            })
            .export(&types, Resolved)
    }
}
