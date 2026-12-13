//! Supply the runtime for the Jellyswarrm library's process entry point.

// Request handling allocates from every worker thread; the system allocator
// (musl's in the container image) serializes that.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    jellyswarrm_proxy::run().await
}
