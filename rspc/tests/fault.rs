#![allow(clippy::unwrap_used)]

use rspc::{
    internal, middleware::Layer, query, Fault, Procedure, ProcedureExt, ProcedureRef, QueryKind,
    ResolverError, Router, TestCaller, TestError,
};

const PRIVATE: &str = "private database diagnostic";

fn lookup(id: u32) -> std::io::Result<Option<u32>> {
    match id {
        0 => Ok(None),
        1 => Err(std::io::Error::other(PRIVATE)),
        _ => Ok(Some(id)),
    }
}

async fn read(_: (), id: u32) -> Result<u32, Fault<String>> {
    let row = lookup(id).map_err(internal)?;
    Ok(row.ok_or_else(|| "missing".to_owned())?)
}

fn write() -> rspc::Mutation<(), u32, u32, Fault<String>> {
    Procedure::builder().mutation(read)
}

#[test]
fn handlers_routes_and_factories_expose_only_the_public_error() {
    let caller =
        TestCaller::new(Router::new().query("read", read).register("write", write)).unwrap();
    let reference: ProcedureRef<QueryKind, u32, u32, String> = query(read).reference();
    let call: rspc::Call<rspc::MutationKind, u32, u32, String> = write.at(1);
    futures_executor::block_on(async {
        assert_eq!(caller.call((), reference.at(2)).await.unwrap(), 2);
        assert!(matches!(
            caller.query((), read, 0).await,
            Err(TestError::Domain(message)) if message == "missing"
        ));
        for result in [
            caller.query((), query(read), 1).await,
            caller.call((), call).await,
        ] {
            assert!(matches!(result, Err(TestError::Internal(d)) if d.contains(PRIVATE)));
        }
    });
}

#[derive(serde::Serialize, specta::Type)]
enum AccessError {
    Denied,
}

impl rspc::Error for AccessError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        ResolverError::from_value(self).into()
    }
    fn http_status(&self) -> u16 {
        403
    }
}

#[test]
fn around_infers_its_public_error_from_question_mark() {
    let layer = Layer::around(|user: u32, (), _, next| async move {
        (user != 0).then_some(()).ok_or(AccessError::Denied)?;
        Ok(next.exec(()).await?)
    });
    let caller = TestCaller::new(Router::new().procedure("read", query(read).with(layer))).unwrap();
    futures_executor::block_on(async {
        assert!(matches!(
            caller.query(0, read, 2).await,
            Err(TestError::Middleware { status: 403, error }) if error == "Denied"
        ));
        assert_eq!(caller.query(1, read, 2).await.unwrap(), 2);
    });
}

fn access() -> Layer<u32, (), (), Fault<AccessError>> {
    Layer::around(|user, (), _, next| async move {
        lookup(user)
            .map_err(internal)?
            .ok_or(Fault::Public(AccessError::Denied))?;
        Ok(next.exec(()).await?)
    })
}

#[test]
fn middleware_preserves_public_status_and_private_diagnostics() {
    let (procedures, types) = Router::new()
        .then(access)
        .query("read", read)
        .build()
        .unwrap();
    let caller = TestCaller::from_procedures(procedures);
    futures_executor::block_on(async {
        assert!(matches!(
            caller.query(0, read, 2).await,
            Err(TestError::Middleware { status: 403, error }) if error == "Denied"
        ));
        assert!(matches!(
            caller.query(1, read, 2).await,
            Err(TestError::Internal(d)) if d.contains(PRIVATE)
        ));
        assert!(matches!(
            caller.query(2, read, 0).await,
            Err(TestError::Domain(message)) if message == "missing"
        ));
    });

    assert_eq!(types.procedures()[0].middleware_errors.len(), 1);
    #[cfg(feature = "typescript")]
    {
        let (_, plain) = Router::new()
            .then(|_: u32| async { Ok::<_, AccessError>(()) })
            .query("read", |_: (), id: u32| async move { Ok::<_, String>(id) })
            .build()
            .unwrap();
        let exporter = rspc::Typescript::default();
        let ts = exporter.export(&types).unwrap();
        assert_eq!(ts, exporter.export(&plain).unwrap());
        assert!(!ts.contains(PRIVATE));
    }
}
