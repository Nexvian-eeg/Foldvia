mod support;
#[tokio::main]
async fn main() {
    let _timer = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let seconds = std::env::var("REMOTELINK_BENCH_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(5)
        .clamp(3, 30);
    if std::env::args().any(|a| a == "--diagnose-low-demand") {
        support::run(
            seconds.max(10),
            "bulk-qos-low-demand",
            support::Network {
                delay_ms: 20,
                jitter_ms: 5,
                cut: true,
                adaptive: true,
                ..support::Network::clean(Some(5_000_000), 500_000)
            },
        )
        .await;
        return;
    }
    if std::env::args().any(|a| a == "--adaptive-only") {
        let baseline = support::Network {
            delay_ms: 20,
            jitter_ms: 5,
            cut: true,
            ..support::Network::clean(Some(5_000_000), 3_333_333)
        };
        support::run(seconds.max(10), "bulk-qos-budget", baseline).await;
        support::run(
            seconds.max(10),
            "bulk-qos-budget",
            support::Network {
                adaptive: true,
                ..baseline
            },
        )
        .await;
        return;
    }
    let low_only = std::env::args().any(|a| a == "--low-demand-only");
    for mbps in [Some(30u64), Some(40), Some(80), None] {
        let rate = mbps.map(|m| m * 1_000_000 / 8);
        let demand = rate.map(|r| r * 2 / 3).unwrap_or(10_000_000);
        if !low_only {
            for name in ["media-only", "bulk-uncoordinated", "bulk-qos-budget"] {
                support::run(seconds, name, support::Network::clean(rate, demand)).await;
            }
            let baseline = support::Network::clean(rate, demand);
            for network in [
                support::Network {
                    delay_ms: 20,
                    jitter_ms: 5,
                    ..baseline
                },
                support::Network {
                    delay_ms: 20,
                    jitter_ms: 5,
                    loss_percent: 1.0,
                    ..baseline
                },
                support::Network {
                    delay_ms: 20,
                    jitter_ms: 5,
                    burst: true,
                    ..baseline
                },
                support::Network {
                    delay_ms: 20,
                    jitter_ms: 5,
                    reorder: true,
                    ..baseline
                },
            ] {
                support::run(seconds, "bulk-qos-budget", network).await;
            }
            if rate.is_some() {
                support::run(
                    seconds.max(10),
                    "bulk-qos-budget",
                    support::Network {
                        delay_ms: 20,
                        jitter_ms: 5,
                        cut: true,
                        ..baseline
                    },
                )
                .await;
                support::run(
                    seconds.max(10),
                    "bulk-qos-budget",
                    support::Network {
                        delay_ms: 20,
                        jitter_ms: 5,
                        cut: true,
                        adaptive: true,
                        ..baseline
                    },
                )
                .await;
            }
        }
        let low = support::Network {
            adaptive: true,
            ..support::Network::clean(rate, rate.unwrap_or(24_000_000) / 10)
        };
        support::run(seconds, "bulk-qos-low-demand", low).await;
        if rate.is_some() {
            support::run(
                seconds.max(10),
                "bulk-qos-low-demand",
                support::Network {
                    delay_ms: 20,
                    jitter_ms: 5,
                    cut: true,
                    ..low
                },
            )
            .await;
        }
    }
}
