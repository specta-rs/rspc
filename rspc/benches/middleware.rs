//! cargo bench -p rspc --bench middleware
//! Single-threaded, warm, in-process calls. Counts requested bytes (including
//! reallocations), not live memory. Timings include the thread-local counters.
#![allow(clippy::unwrap_used)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    time::Instant,
};

use futures_executor::block_on;
use futures_util::{stream, FutureExt, StreamExt};
use rspc::{
    middleware::{Layer, StreamObserver},
    CallOutcome, ContextHeader, ContextHeaderError, Procedure, ProcedureBuilder, Procedures,
    ResolverOutput, Router,
};
use rspc_protocol::{Call, Outcome};

thread_local! { static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) }; }

fn count(size: usize) {
    let (n, b) = COUNTS.get();
    COUNTS.set((n.wrapping_add(1), b.wrapping_add(size)));
}

#[global_allocator]
static ALLOC: Count = Count;
struct Count;

// SAFETY: forward the original pointer and layout to System unchanged.
// The const-initialized counters need no allocation or destructor.
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn measure<T>(name: &str, run: impl Fn() -> T) {
    const N: usize = 2_000;
    drop(black_box(run()));
    COUNTS.set((0, 0));
    drop(black_box(run()));
    let (allocs, bytes) = COUNTS.get();
    let mut samples = [0; 11];
    for ns in &mut samples {
        let start = Instant::now();
        for _ in 0..N {
            drop(black_box(run()));
        }
        *ns = start.elapsed().as_nanos() / N as u128;
    }
    samples.sort_unstable();
    println!("{name:22} {allocs:4} {bytes:6} {:6}", samples[5]);
}

fn map() -> Layer<u32> {
    Layer::map(|ctx, ()| async move { Ok(ctx + 1) })
}

struct Watch(u32);
impl StreamObserver for Watch {
    fn on_finish(&mut self, outcome: CallOutcome) {
        black_box((self.0, outcome));
    }
}

async fn read(ctx: u32, n: u32) -> Result<u32, String> {
    Ok(ctx + n)
}

fn build(depth: usize, router_maps: bool) -> Procedures<u32> {
    let mut router = rspc::Prefix::new();
    let mut query = Procedure::builder::<String>();
    for _ in 0..depth {
        if router_maps {
            router = router.then(map);
        } else {
            query = query.with(map());
        }
    }
    router
        .procedure("read", query.query(read))
        .build()
        .unwrap()
        .0
}

fn stack<O: ResolverOutput<String>>(
    depth: usize,
) -> ProcedureBuilder<String, u32, u32, u32, u32, O, O> {
    let mut builder = Procedure::builder();
    for _ in 0..depth {
        builder = builder.with(map());
    }
    builder
        .with(Layer::transform(|ctx, n, next| async move {
            next.exec(ctx, n).await
        }))
        .with(Layer::<u32>::around(|ctx, _, _, next| async move {
            Ok(next.exec(ctx).await?.hold(ctx).observe_stream(Watch(ctx)))
        }))
}

fn mixed(depth: usize) -> Procedures<u32> {
    let router = (0..depth).fold(rspc::Prefix::new(), |r, _| r.then(map));
    let events = stack(depth).subscription(|ctx, n| async move {
        Ok(stream::iter((0..n).map(move |i| Ok(ctx + i)))
            .chain(stream::pending().take(usize::from(n == 0))))
    });
    let group = router
        .procedure("read", stack(depth).query(read))
        .procedure("events", events);
    Router::new().nest("group", group).build().unwrap().0
}

struct Required;
impl ContextHeader for Required {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant";
    fn parse(_: &str) -> Result<Self, ContextHeaderError> {
        Ok(Self)
    }
}

fn calls(routes: &Procedures<u32>, key: &str, n: u32) {
    let proc = &routes[key];
    let exec = || proc.exec_with_deserializer(black_box(1), black_box(serde_json::Value::from(n)));
    measure("raw EOF", || {
        block_on(async {
            let mut s = exec();
            while let Some(item) = s.next().await {
                black_box(item.unwrap());
            }
        })
    });
    measure("JSON", || {
        block_on(async {
            let mut call = Call::new(exec(), proc.kind(), None);
            if proc.kind() == rspc::ProcedureKind::Query {
                assert_eq!(
                    call.unary(None::<std::future::Ready<()>>).await.outcome,
                    Outcome::Ok
                );
            } else {
                while let Some(frame) = call.next_frame().await {
                    assert!(matches!(frame.outcome, Outcome::Ok | Outcome::Done));
                }
            }
        })
    });
}

fn main() {
    println!("case                    allocs bytes  ns/op");
    let required = Layer::<u32, u32, Required>::map(|ctx, _| async move { Ok(ctx) });
    let query = Procedure::builder().with(required).query(read);
    let (routes, _) = Router::new().procedure("read", query).build().unwrap();
    let proc = &routes["read"];
    measure("missing header", || {
        let mut s = proc.exec_with_deserializer(1, serde_json::Value::from(1));
        assert!(block_on(s.next()).unwrap().is_err());
    });

    for depth in [0, 1, 4, 20] {
        for (site, router) in [("procedure", false), ("router", true)] {
            println!("{site} maps x{depth}");
            let build = || build(depth, router);
            measure("build + drop", build);
            let routes = build();
            measure("lookup", || routes.get(black_box("read")));
            calls(&routes, "read", 1);
        }
        let routes = mixed(depth);
        println!("mixed x{depth} each, unary");
        calls(&routes, "group.read", 1);
        println!("mixed x{depth} each, stream 64");
        calls(&routes, "group.events", 64);
        let events = &routes["group.events"];
        measure("pending + cancel", || {
            let mut s = events.exec_with_deserializer(1, serde_json::Value::from(0));
            assert!(s.next().now_or_never().is_none());
        });
    }
}
