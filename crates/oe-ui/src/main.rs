//! open-emulator: Android on your PC.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use oe_core::core::{Core, CorePaths};
use oe_core::shortcut::LAUNCH;
use oe_ui::app::{App, CORE, EVENTS, WANTED};
use oe_ui::only_one;

fn main() -> iced::Result {
    // The core's background work (downloads, the status poll, update checks) runs on this
    // runtime, which lives as long as the app.
    let runtime = tokio::runtime::Runtime::new().expect("the async runtime starts");
    let _entered = runtime.enter();
    let paths = match CorePaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            rfd::MessageDialog::new()
                .set_title("open-emulator")
                .set_description(format!("open-emulator can't start: {}", error.0))
                .set_level(rfd::MessageLevel::Error)
                .show();
            return Ok(());
        }
    };
    let mut arguments = std::env::args().skip(1);
    let mut wanted = None;
    let mut only_stops = false;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--stop-android" => only_stops = true,
            LAUNCH => wanted = arguments.next().and_then(|app| only_one::app_of(&app)),
            _ => {}
        }
    }
    let door = match only_stops {
        true => None,
        false => match only_one::enter(&paths.user_data, wanted.as_deref()) {
            only_one::Place::First(door) => door,
            only_one::Place::Taken => return Ok(()),
        },
    };
    let (core, events) = Core::start(paths, env!("CARGO_PKG_VERSION"));
    // What the uninstaller runs, so that Android does not go on without anything to stop it.
    if only_stops {
        runtime.block_on(async move {
            let stop = async {
                if core.device_state().await.phase != oe_core::device::EmuPhase::Stopped {
                    core.device_stop().await;
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(90), stop).await;
        });
        std::process::exit(0);
    }
    if core.wants_own_machine() {
        oe_ui::use_direct3d();
    }
    if let Some(door) = door {
        let core = core.clone();
        door.open(move |app| core.called(app));
    }
    *WANTED.lock().unwrap_or_else(|p| p.into_inner()) = wanted;
    let _ = CORE.set(core);
    *EVENTS.lock().unwrap_or_else(|p| p.into_inner()) = Some(events);

    // Inter, the closest open font to Graphite's type, built in so it looks the same on every PC.
    let result = iced::application(App::boot, App::update, App::view)
        .title("open-emulator")
        .theme(App::theme)
        .subscription(App::subscription)
        .font(include_bytes!("../assets/fonts/Inter-Regular.ttf").as_slice())
        .font(include_bytes!("../assets/fonts/Inter-Medium.ttf").as_slice())
        .font(include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice())
        .default_font(oe_ui::theme::REGULAR)
        .window(iced::window::Settings {
            size: iced::Size::new(1100.0, 760.0),
            min_size: Some(iced::Size::new(900.0, 480.0)),
            icon: iced::window::icon::from_file_data(include_bytes!("../assets/icon.png"), None).ok(),
            ..iced::window::Settings::default()
        })
        .exit_on_close_request(false)
        .run();
    // Nothing still running in the background may hold a closed app open. Dropping a runtime
    // waits for its blocking work, and a call stuck on the guest (an adb read, a window of the
    // emulator's that does not answer) would keep the process alive, windowless, until it returned.
    drop(_entered);
    runtime.shutdown_background();
    result
}
