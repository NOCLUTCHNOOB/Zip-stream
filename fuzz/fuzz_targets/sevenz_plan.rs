#![no_main]
use libfuzzer_sys::fuzz_target;
use std::sync::{Arc, OnceLock};
use zs_core::{Config, RangeSource};
use zs_stream::sevenz::plan::read_archive;
use zs_testkit::MemSource;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime")
    })
}

fuzz_target!(|data: &[u8]| {
    let rt = runtime();
    let handle = rt.handle().clone();
    let src: Arc<dyn RangeSource> = Arc::new(MemSource::new(data.to_vec()));
    let cfg = Config { max_entries: 10_000, ..Config::default() };
    // `spawn_blocking` must run inside the runtime, so build the future inside `block_on`.
    let _ = rt.block_on(async move {
        tokio::task::spawn_blocking(move || read_archive(src, handle, &cfg, None)).await
    });
});
