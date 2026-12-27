use std::{env, fs, io::Write, net::TcpListener, path::PathBuf};

const VERSION: &str = "one";

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if env::args().nth(1).as_deref() == Some("generate") {
        let out = PathBuf::from(env::var_os("RSPC_OUT_DIR").unwrap());
        let plan = rspc::Router::<()>::new()
            .query(VERSION, |_, _: ()| async { Ok::<_, String>(1u32) })
            .compile()
            .unwrap();
        fs::write(
            out.join("contract.json"),
            plan.contract().operation_manifest()?.canonical_contract(),
        )?;
        fs::create_dir(out.join("nested"))?;
        fs::write(out.join("nested/stable.ts"), "export {};")?;
        if VERSION == "bad-map" {
            fs::create_dir(out.join("api_t.d.ts.map"))?;
        }
        rspc::Typescript::default()
            .enable_source_maps()
            .export_to(out.join("api.ts"), plan.contract())
            .inspect_err(|_| {
                if out.join("api.ts").is_file() && out.join("api_t.d.ts").is_file() {
                    eprintln!("failed at source map");
                }
            })?;
        return Ok(());
    }

    let listener = TcpListener::bind("127.0.0.1:0")?;
    fs::write("address", listener.local_addr()?.to_string())?;
    for stream in listener.incoming() {
        writeln!(stream?, "{VERSION} {}", std::process::id())?;
    }
    Ok(())
}
