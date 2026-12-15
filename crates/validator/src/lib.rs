//! Support for [`validator`] with [`rspc`] for easy input validation.
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true",
    html_favicon_url = "https://github.com/specta-rs/rspc/blob/main/.github/logo.png?raw=true"
)]

use std::fmt;

use rspc::middleware::{Layer, Transform};
use serde::{ser::SerializeStruct, Serialize};
use specta::{
    datatype::{DataType, Field, List, Map, Primitive, Struct},
    Type, Types,
};
use specta_typescript::Any;
use validator::{Validate, ValidationErrors};

/// Reject invalid inputs with a typed middleware error.
pub fn validate<TCtx, TInput, TResult>(
) -> Transform<TCtx, TInput, TResult, TCtx, TInput, TResult, RspcValidatorError>
where
    TCtx: Send + 'static,
    TInput: Validate + Send + 'static,
    TResult: Send + 'static,
{
    Layer::validate(|input: &TInput| input.validate().map_err(RspcValidatorError))
}

#[derive(Clone)]
pub struct RspcValidatorError(ValidationErrors);

impl fmt::Debug for RspcValidatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl fmt::Display for RspcValidatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl std::error::Error for RspcValidatorError {}

impl rspc::Error for RspcValidatorError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }
}

impl Serialize for RspcValidatorError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut s = serializer.serialize_struct("RspcValidatorError", 2)?;
        s.serialize_field("~rspc.validator", &true)?;
        s.serialize_field("errors", &self.0.field_errors())?;
        s.end()
    }
}

/// The datatype of `validator::ValidationErrors::field_errors`, which is what the
/// `errors` field of [`RspcValidatorError`] serializes to: a map of field name to a list
/// of `validator::ValidationError`s.
fn validation_errors_type(types: &mut Types) -> DataType {
    let validation_error = Struct::named()
        .field("code", Field::new(Primitive::str.into()))
        .field(
            "message",
            Field::new(DataType::Nullable(Box::new(Primitive::str.into()))),
        )
        .field(
            "params",
            Field::new(Map::new(Primitive::str.into(), <Any as Type>::definition(types)).into()),
        )
        .build();

    Map::new(
        Primitive::str.into(),
        DataType::List(List::new(validation_error)),
    )
    .into()
}

impl Type for RspcValidatorError {
    fn definition(types: &mut Types) -> DataType {
        Struct::named()
            .field(
                "~rspc.validator",
                Field::new(DataType::Primitive(Primitive::bool)),
            )
            .field("errors", Field::new(validation_errors_type(types)))
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use rspc::{Procedure, Router, Typescript};
    use serde_json::json;
    use validator::{ValidationError, ValidationErrorsKind};

    #[derive(serde::Deserialize, Type)]
    struct Input {
        name: String,
    }

    impl Validate for Input {
        fn validate(&self) -> Result<(), ValidationErrors> {
            if !self.name.is_empty() {
                return Ok(());
            }
            let mut errors = ValidationErrors::new();
            errors.add("name", ValidationError::new("length"));
            Err(errors)
        }
    }

    fn exported_types() -> String {
        let (_, types) = Router::<()>::new()
            .procedure(
                "validate",
                Procedure::builder::<String>()
                    .with(validate())
                    .query(|_, _: Input| async move { Ok(()) }),
            )
            .build()
            .expect("router should build");

        Typescript::default()
            .export(&types)
            .expect("export should succeed")
    }

    #[test]
    fn typescript_type_matches_the_serialized_error() {
        let ts = exported_types();
        assert!(ts.contains("error: string, middlewareError:"), "{ts}");

        assert!(
            ts.contains("\"~rspc.validator\""),
            "the error type should describe the `~rspc.validator` marker, got:\n{ts}"
        );
        assert!(
            ts.contains("errors: { [key in string]: "),
            "the error type should describe the `errors` map, got:\n{ts}"
        );

        let mut errors = ValidationErrors::new();
        errors.0.insert(
            "name".into(),
            ValidationErrorsKind::Field(vec![ValidationError::new("length")]),
        );
        let value = serde_json::to_value(RspcValidatorError(errors)).expect("should serialize");
        let value = value
            .as_object()
            .expect("error should serialize as an object");

        assert_eq!(value.get("~rspc.validator"), Some(&json!(true)));
        assert!(
            value["errors"]
                .as_object()
                .expect("`errors` should serialize as an object")
                .contains_key("name"),
            "expected field errors for `name`"
        );
    }
}
