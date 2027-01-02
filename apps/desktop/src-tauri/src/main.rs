#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

// The launcher outlives its parent process. A closed diagnostic pipe must
// never unwind through an Explorer or User32 callback. Also tee to the rolling
// client log because `windows_subsystem = "windows"` discards stderr in release.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let line = format!($($arg)*);
        crate::client_log::write_line(&line);
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }};
}

mod client_log;
#[cfg(windows)]
mod desktop_bar;
mod host;
mod icons;
mod launcher;
#[cfg(windows)]
mod local_server;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod local_server_types;
#[cfg(target_os = "macos")]
mod macos_local_server;
#[cfg(target_os = "macos")]
mod macos_remote;
mod model;
#[cfg(windows)]
mod notification_bridge;
#[cfg(windows)]
mod preview_bitmap;
#[cfg(windows)]
mod profile_commands;
#[cfg_attr(not(windows), allow(dead_code))]
mod profiles;
#[cfg(windows)]
mod remote;
mod settings;
mod shell;
#[cfg(windows)]
mod task_view;
#[cfg(windows)]
mod tray_bridge;
#[cfg(windows)]
mod tray_menu;
#[cfg_attr(not(windows), allow(dead_code))]
mod window_layout_store;

use tauri::Manager;

const BACKGROUND_ARG: &str = "--background";

fn main() {
    client_log::init();
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(any(windows, target_os = "macos"))]
        let directory = model::Directory::empty_remote();
        #[cfg(not(any(windows, target_os = "macos")))]
        let directory = model::Directory::demo()?;
        let host = host::Host::new(directory);
        let builder = tauri::Builder::default();
        // Our surfaces receive window-bound pointer and keyboard messages. Tao's
        // optional raw-device registration can prevent the launcher's shortcut
        // hook from receiving Win+R while one of those surfaces is foreground.
        #[cfg(windows)]
        let builder = builder.device_event_filter(tauri::DeviceEventFilter::Always);
        builder
            .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
                #[cfg(windows)]
                if let Some(action) = shell::jumplist::parse_cli_action(&args) {
                    host::handle_shell_action(app, action);
                    return;
                }
                if !args.iter().any(|arg| arg == BACKGROUND_ARG) {
                    launcher::show_or_report(app);
                }
            }))
            .manage(host)
            .setup(move |app| {
                let config_dir = app.path().app_config_dir()?;
                let app_settings = settings::AppSettings::load(config_dir.clone());
                app.manage(app_settings);
                let window = app
                    .get_webview_window("main")
                    .ok_or("Missing main window")?;
                shell::initialize_library(&window)?;
                launcher::initialize(app.handle(), &window)?;
                let layout_store = std::sync::Arc::new(
                    window_layout_store::WindowLayoutStore::new(config_dir.clone()),
                );
                app.manage(layout_store.clone());
                #[cfg(target_os = "macos")]
                {
                    let initial_shortcut = app
                        .state::<settings::AppSettings>()
                        .parsed_launcher_shortcut();
                    launcher::apply_launcher_shortcut(app.handle(), initial_shortcut);
                    let mac_local_server =
                        macos_local_server::MacLocalServer::new(config_dir.clone());
                    mac_local_server.initialize(app.handle());
                    app.manage(mac_local_server);
                    let mac_remotes =
                        macos_remote::MacRemotes::new(config_dir.clone(), layout_store);
                    mac_remotes.initialize(app.handle());
                    app.manage(mac_remotes);
                }
                #[cfg(windows)]
                {
                    app.manage(std::sync::Arc::new(task_view::TaskView::new(
                        config_dir.clone(),
                    )));
                    let local_server = local_server::LocalServer::new(config_dir.clone());
                    app.manage(local_server);
                    app.state::<local_server::LocalServer>()
                        .initialize(app.handle());
                    let profiles = profile_commands::Profiles::new(config_dir);
                    profiles.initialize(app.handle());
                    app.manage(profiles);
                    desktop_bar::init(app.handle());
                    notification_bridge::init(app.handle());
                }
                #[cfg(windows)]
                if shell::jumplist::parse_cli_action(std::env::args().skip(1)).is_some() {
                    app.handle().exit(0);
                    return Ok(());
                }
                if !std::env::args_os().skip(1).any(|arg| arg == BACKGROUND_ARG) {
                    launcher::show(app.handle())?;
                }
                Ok(())
            })
            .invoke_handler(tauri::generate_handler![
                host::directory_snapshot,
                host::open_mapped_window,
                #[cfg(windows)]
                host::focus_presented_window,
                host::select_remote_display,
                host::run_remote_command,
                #[cfg(any(windows, target_os = "macos"))]
                host::search_remote_applications,
                #[cfg(any(windows, target_os = "macos"))]
                host::launch_remote_application,
                #[cfg(any(windows, target_os = "macos"))]
                host::read_window_asset,
                #[cfg(windows)]
                host::exchange_clipboard,
                #[cfg(windows)]
                host::set_remote_microphone,
                #[cfg(any(windows, target_os = "macos"))]
                host::set_remote_session_audio,
                #[cfg(any(windows, target_os = "macos"))]
                host::set_remote_session_microphone,
                #[cfg(windows)]
                host::cancel_exchange,
                #[cfg(windows)]
                tray_bridge::set_remote_tray_icon_mapped,
                #[cfg(windows)]
                tray_bridge::activate_remote_tray_icon,
                host::close_mapped_window,
                host::control_media,
                host::set_window_progress,
                host::show_library,
                host::dismiss_launcher,
                launcher::set_launcher_page,
                launcher::set_shortcut_recording,
                launcher::is_launcher_visible,
                settings::get_app_settings,
                settings::set_app_settings,
                settings::list_local_microphones,
                #[cfg(windows)]
                launcher::is_uac_prompt_active,
                #[cfg(windows)]
                profile_commands::list_remote_profiles,
                #[cfg(windows)]
                profile_commands::save_remote_profile,
                #[cfg(windows)]
                profile_commands::remove_remote_profile,
                #[cfg(windows)]
                profile_commands::connect_remote_profile,
                #[cfg(windows)]
                profile_commands::disconnect_remote_profile,
                #[cfg(windows)]
                profile_commands::pick_remote_identity,
                #[cfg(windows)]
                profile_commands::pair_remote_profile,
                #[cfg(windows)]
                profile_commands::inspect_remote_identity,
                #[cfg(windows)]
                profile_commands::switch_remote_view_mode,
                #[cfg(target_os = "macos")]
                macos_remote::list_remote_profiles,
                #[cfg(target_os = "macos")]
                macos_remote::save_remote_profile,
                #[cfg(target_os = "macos")]
                macos_remote::remove_remote_profile,
                #[cfg(target_os = "macos")]
                macos_remote::connect_remote_profile,
                #[cfg(target_os = "macos")]
                macos_remote::disconnect_remote_profile,
                #[cfg(target_os = "macos")]
                macos_remote::pick_remote_identity,
                #[cfg(target_os = "macos")]
                macos_remote::pair_remote_profile,
                #[cfg(target_os = "macos")]
                macos_remote::inspect_remote_identity,
                #[cfg(target_os = "macos")]
                macos_remote::switch_remote_view_mode,
                #[cfg(target_os = "macos")]
                macos_remote::toggle_remote_fullscreen,
                #[cfg(windows)]
                local_server::get_local_server_snapshot,
                #[cfg(windows)]
                local_server::save_local_server_config,
                #[cfg(windows)]
                local_server::generate_local_pairing_code,
                #[cfg(windows)]
                local_server::clear_local_pairing_code,
                #[cfg(windows)]
                local_server::export_local_pairing_bundle,
                #[cfg(windows)]
                local_server::revoke_local_authorized_client,
                #[cfg(windows)]
                local_server::disconnect_local_server_clients,
                #[cfg(windows)]
                local_server::control_local_server_session,
                #[cfg(windows)]
                local_server::setup_local_server_service,
                #[cfg(windows)]
                local_server::reset_local_server_service,
                #[cfg(target_os = "macos")]
                macos_local_server::get_local_server_snapshot,
                #[cfg(target_os = "macos")]
                macos_local_server::save_local_server_config,
                #[cfg(target_os = "macos")]
                macos_local_server::generate_local_pairing_code,
                #[cfg(target_os = "macos")]
                macos_local_server::clear_local_pairing_code,
                #[cfg(target_os = "macos")]
                macos_local_server::export_local_pairing_bundle,
                #[cfg(target_os = "macos")]
                macos_local_server::revoke_local_authorized_client,
                #[cfg(target_os = "macos")]
                macos_local_server::disconnect_local_server_clients,
                #[cfg(target_os = "macos")]
                macos_local_server::control_local_server_session,
                #[cfg(target_os = "macos")]
                macos_local_server::setup_local_server_service,
                #[cfg(target_os = "macos")]
                macos_local_server::reset_local_server_service,
                #[cfg(target_os = "macos")]
                macos_local_server::open_macos_privacy_settings,
                #[cfg(target_os = "macos")]
                macos_local_server::install_macos_virtual_hid,
            ])
            .build(tauri::generate_context!())?
            .run(|app, event| {
                #[cfg(target_os = "macos")]
                if let tauri::RunEvent::Reopen {
                    has_visible_windows,
                    ..
                } = event
                {
                    let main_hidden_or_minimized = app
                        .get_webview_window("main")
                        .map(|w| {
                            !w.is_visible().unwrap_or(false) || w.is_minimized().unwrap_or(false)
                        })
                        .unwrap_or(true);
                    if !has_visible_windows || main_hidden_or_minimized {
                        launcher::show_or_report(app);
                    } else {
                        let _ = app.show();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.set_focus();
                        }
                    }
                    return;
                }
                if matches!(event, tauri::RunEvent::Exit) {
                    #[cfg(windows)]
                    {
                        shell::shutdown_library();
                        shell::clear_jumplists();
                        tray_bridge::remove_all(app);
                        notification_bridge::remove_all();
                        app.state::<host::Host>().shutdown();
                        app.state::<local_server::LocalServer>().shutdown();
                    }
                    #[cfg(target_os = "macos")]
                    {
                        app.state::<macos_remote::MacRemotes>().shutdown();
                        app.state::<macos_local_server::MacLocalServer>().shutdown();
                    }
                    launcher::shutdown(app);
                }
            });
        Ok(())
    })();
    if let Err(error) = result {
        diagnostic!("AnyRemote could not start: {error}");
        std::process::exit(1);
    }
}
