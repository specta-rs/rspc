use std::fmt;

use rspc::{Procedure, ProcedureError, Router};
use serde::Serialize;
use specta::Type;

#[test]
fn errors() {
    let router = <Router>::new()
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        )
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        );

    assert_eq!(
        format!("{:?}", router.build().unwrap_err()),
        "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:12:13 Duplicate: rspc/tests/router.rs:14:10\n]"
    );

    let router = <Router>::new()
        .procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        )
        .merge(<Router>::new().procedure(
            "abc",
            Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
        ));

    assert_eq!(format!("{:?}", router.build().unwrap_err()), "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:31:13 Duplicate: rspc/tests/router.rs:27:13\n]");

    let router = <Router>::new()
        .nest(
            "abc",
            <Router>::new().procedure(
                "kjl",
                Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
            ),
        )
        .nest(
            "abc",
            <Router>::new().procedure(
                "def",
                Procedure::builder().query(|_, _: ()| async { Ok::<_, Infallible>(()) }),
            ),
        );

    assert_eq!(format!("{:?}", router.build().unwrap_err()), "[Duplicate procedure at path [\"abc\"]. Original: rspc/tests/router.rs:41:17 Duplicate: rspc/tests/router.rs:44:10\n]");
}

#[test]
fn setup_runs_router_first_then_procedures_in_key_order() {
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));

    let procedure = || {
        Procedure::builder()
            .setup({
                let seen = seen.clone();
                move |_state, meta| {
                    seen.lock()
                        .unwrap()
                        .push(format!("procedure:{}", meta.name()))
                }
            })
            .query(|_, _: ()| async { Ok::<_, Infallible>(()) })
    };

    let router = <Router>::new()
        .setup({
            let seen = seen.clone();
            move |_state| seen.lock().unwrap().push("router".to_string())
        })
        .nest(
            "users",
            <Router>::new()
                // Registered out of order to assert procedure setup runs in sorted key order.
                .procedure("list", procedure())
                .procedure("get", procedure()),
        );

    router.build().unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "router".to_string(),
            "procedure:users.get".to_string(),
            "procedure:users.list".to_string(),
        ]
    );
}

#[derive(Type, Debug)]
pub enum Infallible {}

impl fmt::Display for Infallible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Serialize for Infallible {
    fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        unreachable!()
    }
}

impl std::error::Error for Infallible {}

impl rspc::Error for Infallible {
    fn into_procedure_error(self) -> ProcedureError {
        unreachable!()
    }
}
