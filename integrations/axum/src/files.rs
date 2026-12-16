use std::{borrow::Cow, collections::BTreeMap};

use rspc::typescript::{resolve_serde_types, Phase, Resolved};
use specta::{datatype::DataType, Type, Types};
use specta_typescript::{Error, Exporter};

struct File {
    kind: &'static str,
    path: &'static str,
    max_bytes: u64,
    fields: [(&'static str, DataType); 3],
}

/// Collect standalone HTTP transfers for a separate TypeScript module.
/// Only public wire types and byte budgets are exported, never auth configuration.
#[derive(Default)]
pub struct FileBindings {
    types: Types,
    entries: BTreeMap<&'static str, File>,
}

impl FileBindings {
    #[cfg(feature = "upload")]
    pub fn upload<I: Type, O: Type, E: Type>(
        mut self,
        name: &'static str,
        op: &crate::upload::Operation<I, O, E>,
    ) -> Self {
        let fields = [
            ("input", I::definition(&mut self.types)),
            ("output", O::definition(&mut self.types)),
            ("error", E::definition(&mut self.types)),
        ];
        self.add(
            name,
            File {
                kind: "upload",
                path: op.path,
                max_bytes: op.config.file_bytes as u64,
                fields,
            },
        )
    }

    #[cfg(feature = "download")]
    pub fn download<I: Type, E: Type, M: Type>(
        mut self,
        name: &'static str,
        op: &crate::download::Operation<I, E, M>,
    ) -> Self {
        let fields = [
            ("input", I::definition(&mut self.types)),
            ("error", E::definition(&mut self.types)),
            ("middlewareError", M::definition(&mut self.types)),
        ];
        self.add(
            name,
            File {
                kind: "download",
                path: op.path,
                max_bytes: op.limits.max_bytes,
                fields,
            },
        )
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

    /// Render a module exporting `files`. The optional type marker has no runtime cost.
    pub fn export(self) -> Result<String, Error> {
        let Self { types, mut entries } = self;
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
        Exporter::from(specta_typescript::Typescript::default())
            .framework_runtime(move |mut fw| {
                let mut out = fw.render_types()?.into_owned();
                out += "\nexport const files = {\n";
                for (name, file) in &entries {
                    let File {kind, path, max_bytes, fields} = file;
                    let name = serde_json::json!(name);
                    out += &format!(
                        r#"  {name}: {{ kind: "{kind}", path: "{path}", maxBytes: {max_bytes} }} as import("@rspc/client").FileRoute<{{ kind: "{kind}"; "#
                    );
                    for (field, ty) in fields {
                        out += &format!("{field}: {}; ", fw.reference(ty)?);
                    }
                    out += "}>,\n";
                }
                out += "} as const;";
                Ok(Cow::Owned(out))
            })
            .export(&types, Resolved)
    }
}
