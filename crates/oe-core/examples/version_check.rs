//! Scratch boot check. NOT to be committed.
//! `version_check start <profile> <root>`: boot and leave running (the decoy).
//! `version_check check <profile> <root> <shot.png>`: prepare, quick start, facts, screenshot, stop.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use oe_core::core::{Core, CoreEvent, CorePaths};
use oe_core::device::EmuPhase;
use oe_engine::layout::avd_dir;
use oe_engine::layout::SdkLayout;
use oe_engine::profiles::ProfileId;
use oe_engine::sdk::find_process::find_qemu_pids;
use oe_engine::sdk::running;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mode, name, root) = (args[0].as_str(), args[1].as_str(), PathBuf::from(&args[2]));
    let profile = ProfileId::parse(name).expect("profile");
    let (core, mut events) = Core::start(CorePaths::discover().unwrap(), "check");
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let CoreEvent::Log(_, line) = event {
                println!("EMU {line}");
            }
        }
    });

    let state = core.device_set_profile(profile).await;
    println!("CHECK profile={name} avd={:?} phase={:?} provisioned={} error={:?}", state.avd, state.phase, state.provisioned, state.error);
    // Detects acceleration too: without it the engine boots with acceleration off.
    let checks = core.run_setup_checks().await;
    if mode == "stop" {
        let stopped = core.device_stop().await;
        println!("CHECK stopped phase={:?} error={:?}", stopped.phase, stopped.error);
        return;
    }
    if state.phase == EmuPhase::Running {
        println!("CHECK ABORT already running");
        std::process::exit(2);
    }
    let avd = state.avd.clone().expect("avd");
    let layout = SdkLayout::new(&root);

    if mode == "check" {
        for step in checks {
            println!("CHECK setup {}: {:?}: {}", step.id, step.status, step.detail);
        }
        let t = Instant::now();
        let prepared = core.device_prepare().await;
        println!("CHECK prepare took {}s phase={:?} boot={} provisioned={} error={:?}", t.elapsed().as_secs(), prepared.phase, prepared.boot_completed, prepared.provisioned, prepared.error);
        if core.device_state().await.phase == EmuPhase::Running {
            let stopped = core.device_stop().await;
            println!("CHECK stopped after prepare phase={:?}", stopped.phase);
        }
    }

    let t = Instant::now();
    let started = core.device_start().await;
    println!("CHECK start returned after {}s phase={:?} error={:?}", t.elapsed().as_secs(), started.phase, started.error);
    let mut booted = core.device_state().await;
    while !booted.boot_completed && t.elapsed() < Duration::from_secs(300) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        booted = core.device_state().await;
    }
    println!(
        "CHECK booted={} after {}s android={:?} api={:?} snapshot={} error={:?}",
        booted.boot_completed, t.elapsed().as_secs(), booted.android_version, booted.api, booted.snapshot, booted.error
    );
    let status = core.client().status(oe_engine::no_log()).await;
    println!("CHECK status {}", status.stdout.join(" | "));
    let own = running::find(&avd_dir(&layout, &avd), Some(&root.join("home").join(".android")));
    println!("CHECK discovery {:?}", own.as_ref().map(|e| (e.pid, e.serial(), e.avd_dir.clone())));
    println!("CHECK qemu pids by name {:?}", find_qemu_pids(&avd).await);

    let facts = core
        .client()
        .shell(
            "wm size; wm density; getprop ro.build.version.release; getprop ro.build.display.id; getprop ro.product.cpu.abilist; pm list packages | wc -l; cat /proc/uptime",
            oe_engine::no_log(),
            Some(Duration::from_secs(30)),
        )
        .await;
    println!("CHECK facts {}", facts.stdout.join(" | "));

    if mode == "check" || mode == "quick" {
        if let (Some(shot), Some(png)) = (args.get(3), core.screenshot().await) {
            std::fs::write(shot, png).unwrap();
            println!("CHECK screenshot {shot}");
        }
        let stopped = core.device_stop().await;
        println!("CHECK stopped phase={:?}", stopped.phase);
    }
    if mode == "start" {
        // Hold, so the decoy's launcher stays up with it.
        loop {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }
    std::process::exit(if booted.boot_completed { 0 } else { 1 });
}
