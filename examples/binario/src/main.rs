//! An example of exposing rspc via Binario (instead of Serde) w/ Axum.
//! This is more to prove it's possible than something you should actually copy.

use axum::{
    body::{to_bytes, Body},
    http::{header, request::Parts, HeaderMap, Response as HttpResponse},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rspc::{DynInput, Procedure, ProcedureBuilder, Procedures, ResolverInput, ResolverOutput};
use rspc_binario::BinarioOutput;
use specta::Type;
use std::{convert::Infallible, marker::PhantomData};
use tower_http::cors::{Any, CorsLayer};

/// The application's error type. Binario input errors never become this type; they are
/// reported as `ProcedureError::Deserialize` (and therefore `400 BadInput`) by the framework.
#[derive(Debug, Type)]
pub struct Error;

impl rspc::Error for Error {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::new("domain error", None::<std::io::Error>).into()
    }
}

type Ctx = ();
pub struct BaseProcedure<TErr = Error>(PhantomData<TErr>);
impl<TErr> BaseProcedure<TErr> {
    pub fn builder<TInput, TResult>(
    ) -> ProcedureBuilder<TErr, Ctx, Ctx, TInput, TInput, TResult, TResult>
    where
        TErr: rspc::Error,
        TInput: ResolverInput,
        TResult: ResolverOutput<TErr>,
    {
        Procedure::builder() // You add default middleware here
    }
}

#[derive(Debug, Clone, binario::Encode, binario::Decode, Type)]
pub struct Input {
    name: String,
}

pub fn mount() -> rspc::Router<()> {
    rspc::Router::new()
        .procedure("binario", {
            <BaseProcedure>::builder()
                .with(rspc_binario::binario())
                .query(|_, input: Input| async move { Ok(input) })
        })
        .procedure("streaming", {
            <BaseProcedure>::builder()
                .with(rspc_binario::binario())
                .query(|_, input: Input| async move {
                    Ok(rspc::Stream(futures::stream::iter([
                        input.clone(),
                        input.clone(),
                        input,
                    ])))
                })
        })
}

#[tokio::main]
async fn main() {
    let router = mount();
    let (procedures, _types) = router.build().unwrap();

    // We disable CORS because this is just an example. DON'T DO THIS IN PRODUCTION!
    let cors = CorsLayer::new()
        .allow_methods(Any)
        .allow_headers(Any)
        .allow_origin(Any);

    let app = axum::Router::new()
        .route("/", get(|| async { "Hello 'rspc'!" }))
        .nest("/rspc", rspc_binario_handler(procedures))
        .layer(cors);

    let addr = "[::]:4000".parse::<std::net::SocketAddr>().unwrap(); // This listens on IPv6 and IPv4
    println!("listening on http://{}/rspc/binario", addr);
    axum::serve(tokio::net::TcpListener::bind(addr).await.unwrap(), app)
        .await
        .unwrap();
}

fn into_axum_response(response: HttpResponse<Vec<u8>>) -> Response {
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, Body::from(body))
}

pub fn rspc_binario_handler(procedures: Procedures<()>) -> axum::Router {
    // This endpoint lacks batching, SFMs and more but that's not really the point of this example.
    axum::Router::new().route(
        "/binario",
        post({
            let procedures = procedures.clone();

            move |parts: Parts, body: Body| async move {
                let ctx = ();

                // if parts.headers.get("Content-Type") != Some(&"text/x-binario".parse().unwrap()) {
                //     // TODO: Error handling
                // }

                let mut params = form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes());
                let procedure_name = params
                    .find(|(key, _)| key == "procedure")
                    .map(|(_, value)| value)
                    .unwrap(); // TODO: Error handling

                let procedure = procedures.get(&procedure_name).unwrap(); // TODO: Error handling

                // The body is buffered because Binario's decode futures are not `Send`. A failure
                // to read it is a `400 BadInput` (`PROTOCOL.md` IN-07).
                let bytes = match to_bytes(body, 2 * 1024 * 1024).await {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        return into_axum_response(rspc_http::bad_input_response(
                            "failed reading request body",
                        ))
                    }
                };

                let mut input = Some(rspc_binario::BinarioInput::from_bytes(bytes.to_vec()));
                let mut stream = procedure.exec(ctx.clone(), DynInput::new_value(&mut input));

                // Input deserialization happens before the procedure runs, so a malformed body is
                // reported as `400 BadInput` instead of a `422` domain error.
                if let Some(err) = stream.take_immediate_error() {
                    let (response, _detail) = rspc_http::handle_immediate_error(err);
                    return into_axum_response(response);
                }

                let mut headers = HeaderMap::new();
                headers.insert(header::CONTENT_TYPE, "text/x-binario".parse().unwrap());

                let mut first = true;
                (
                    headers,
                    Body::from_stream(stream.map(move |v| {
                        let mut buf = match v {
                            Ok(v) => v.as_value::<BinarioOutput>().unwrap().0,
                            // The response has already started, so the error can only be
                            // reported in the body.
                            Err(err) => format!("{err:?}").into_bytes(),
                        };

                        if first {
                            first = false;
                        } else {
                            let mut framed = vec![b'\n', b'\n'];
                            framed.append(&mut buf);
                            buf = framed;
                        }

                        Ok::<_, Infallible>(buf)
                    })),
                )
                    .into_response()
            }
        }),
    )
}
