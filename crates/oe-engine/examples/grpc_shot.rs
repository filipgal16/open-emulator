//! Saves one frame of a running emulator's gRPC screen as raw RGBA, for a look at what it shows.
//! `cargo run -p oe-engine --example grpc_shot -- <out.rgba> <AVD folder> [emulator home]` prints
//! `width height`. The AVD folder is the running AVD's `<name>.avd`.

use oe_engine::grpc::{discover, EmulatorGrpc};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = args.first().expect("output file");
    let avd_dir = std::path::PathBuf::from(args.get(1).expect("AVD folder"));
    let home = args.get(2).map(std::path::PathBuf::from);
    let (port, token) = discover(&avd_dir, home.as_deref()).expect("that AVD is not running");
    let grpc = EmulatorGrpc::connect(port, token).await.expect("connect");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(20), grpc.screenshot())
        .await
        .expect("no answer in 20 s")
        .expect("screenshot");
    std::fs::write(out, frame.rows().expect("a picture").iter().collect::<Vec<_>>().concat()).expect("write");
    println!("{} {}", frame.width, frame.height);
}
