mod support;
#[tokio::main]
async fn main() {
    let _timer = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let seconds = std::env::var("REMOTELINK_BENCH_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(5)
        .clamp(2, 30);
    for name in ["media-only", "bulk-uncoordinated", "bulk-qos-budget"] {
        support::run(
            seconds,
            name,
            support::Network::clean(Some(1_500_000), 1_000_000),
        )
        .await;
    }
}
