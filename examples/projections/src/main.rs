mod projects;

use futures_executor::block_on;
use projects::{detail, details, router, summaries, summary, Context};
use rspc::{TestCaller, Typescript};

fn main() {
    let (procedures, types) = router().build().unwrap();
    Typescript::default()
        .export_to(concat!(env!("CARGO_MANIFEST_DIR"), "/bindings.ts"), &types)
        .unwrap();

    let caller = TestCaller::from_procedures(procedures);
    let ctx = Context::sample(7, true);
    let mut previous = 0;
    let mut report = |query: &str, json: String| {
        let reads = ctx.note_reads();
        println!(
            "{query}: {} note reads, {} JSON bytes\n{json}",
            reads - previous,
            json.len()
        );
        previous = reads;
    };
    block_on(async {
        let one = caller.query(ctx.clone(), summary, 1).await.unwrap();
        report("summary", serde_json::to_string(&one).unwrap());
        let many = caller.query(ctx.clone(), summaries, ()).await.unwrap();
        report("summaries", serde_json::to_string(&many).unwrap());
        let one = caller.query(ctx.clone(), detail, 1).await.unwrap();
        report("detail", serde_json::to_string(&one).unwrap());
        let many = caller.query(ctx.clone(), details, ()).await.unwrap();
        report("details", serde_json::to_string(&many).unwrap());
    });
}

#[cfg(test)]
mod tests;
