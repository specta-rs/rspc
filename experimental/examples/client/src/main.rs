// These legacy Axum bindings use procedure names as types. This example calls only a subset.
#[allow(dead_code, non_camel_case_types)]
mod bindings;

#[tokio::main]
async fn main() {
    let client = rspc_client::Client::new("http://[::]:4000/rspc");

    println!("{:?}", client.exec::<bindings::version>(()).await);
    println!(
        "{:?}",
        client
            .exec::<bindings::echo>("Some random string!".into())
            .await
    );
    println!(
        "{:?}",
        client
            .exec::<bindings::sendMsg>("Hello from rspc Rust client!".into())
            .await
    );

    // TODO: Subscription example.
}
