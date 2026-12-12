#![allow(clippy::unwrap_used, clippy::panic)]

use futures_executor::block_on;
use futures_util::stream;
use rspc::{
    middleware::Middleware, DynInput, Error, Procedure, ProcedureError, ResolverError, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use specta::Type;

#[allow(dead_code)]
#[derive(Debug, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    Forbidden,
    InvalidInput(String),
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

#[derive(Deserialize, Type)]
struct AddInput {
    a: i32,
    b: i32,
}

#[test]
fn invalid_input_returns_deserialize_error_not_panic() {
    block_on(async {
        let (procedures, _) = Router::<()>::new()
            .procedure(
                "add",
                Procedure::builder::<AppError>()
                    .query(|_, input: AddInput| async move { Ok(input.a + input.b) }),
            )
            .build()
            .unwrap();

        let proc = procedures.get("add").unwrap();

        // Valid input succeeds
        let mut s = proc.exec_with_deserializer((), json!({ "a": 2, "b": 3 }));
        let val = s.next().await.unwrap().unwrap();
        let serialized = serde_json::to_value(val.as_serialize().unwrap()).unwrap();
        assert_eq!(serialized, json!(5));
        assert!(s.next().await.is_none());

        // Wrong field type returns Deserialize error (not Unwind / panic)
        let mut s = proc.exec_with_deserializer((), json!({ "a": "not-a-number", "b": 3 }));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err, ProcedureError::Deserialize(_)),
            "expected Deserialize error, got {err:?}"
        );
        assert!(s.next().await.is_none());

        // Missing field returns Deserialize error
        let mut s = proc.exec_with_deserializer((), json!({ "a": 1 }));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Deserialize(_)));
        assert!(s.next().await.is_none());

        // Passing a DynInput::new_value to a serde-deserialized procedure returns Deserialize error
        let mut wrong_val = 99u32;
        let mut s = proc.exec((), DynInput::new_value(&mut wrong_val));
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Deserialize(_)));
        assert!(s.next().await.is_none());
    });
}

#[test]
fn domain_error_and_middleware_and_subscription_execution() {
    block_on(async {
        let auth = Middleware::<AppError, bool, i32, i32, String, i32, i32>::new(
            |is_authed, input, next| async move {
                if !is_authed {
                    return Err(AppError::Forbidden);
                }
                next.exec("alice".to_string(), input * 2).await
            },
        );

        let (procedures, _) = Router::<bool>::new()
            .procedure(
                "double",
                Procedure::builder::<AppError>().with(auth).query(
                    |user: String, n: i32| async move {
                        assert_eq!(user, "alice");
                        Ok(n)
                    },
                ),
            )
            .procedure(
                "ticks",
                Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                    Ok(stream::iter((0..count).map(Ok::<_, AppError>)))
                }),
            )
            .procedure(
                "panicky",
                Procedure::builder::<AppError>().query(|_, _: ()| async move {
                    panic!("unexpected resolver panic");
                    #[allow(unreachable_code)]
                    Ok(())
                }),
            )
            .build()
            .unwrap();

        // Middleware allows authorized request and transforms input
        let mut s = procedures
            .get("double")
            .unwrap()
            .exec_with_deserializer(true, json!(21));
        let out =
            serde_json::to_value(s.next().await.unwrap().unwrap().as_serialize().unwrap()).unwrap();
        assert_eq!(out, json!(42));

        // Middleware rejects unauthorized request with typed ResolverError
        let mut s = procedures
            .get("double")
            .unwrap()
            .exec_with_deserializer(false, json!(21));
        let err = s.next().await.unwrap().unwrap_err();
        match err {
            ProcedureError::Resolver(r) => {
                assert_eq!(
                    serde_json::to_value(r.value()).unwrap(),
                    json!({ "code": "Forbidden" })
                );
            }
            other => panic!("expected Resolver error, got {other:?}"),
        }

        // Subscription yields all items in order then terminates
        let mut s = procedures
            .get("ticks")
            .unwrap()
            .exec_with_deserializer(true, json!(3));
        let mut collected = Vec::new();
        while let Some(item) = s.next().await {
            let v = serde_json::to_value(item.unwrap().as_serialize().unwrap()).unwrap();
            collected.push(v);
        }
        assert_eq!(collected, vec![json!(0), json!(1), json!(2)]);

        // Panic inside resolver yields ProcedureError::Unwind cleanly
        let mut s = procedures
            .get("panicky")
            .unwrap()
            .exec_with_deserializer(true, Value::Null);
        let err = s.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ProcedureError::Unwind(_)));
        assert!(s.next().await.is_none());
    });
}
