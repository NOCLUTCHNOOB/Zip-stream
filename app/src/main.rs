// No console window behind the app on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use zs_app::{Action, CancellationToken, Done, Failure, Found, Job, Kind, Progress};

#[derive(Default)]
struct Shared {
    looking: CancellationToken,
    /// One job at a time.
    running: Option<CancellationToken>,
    /// The only folder the page can ask to have opened.
    result: Option<PathBuf>,
}

#[derive(Default)]
struct App(Mutex<Shared>);

impl App {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[tauri::command]
async fn look(app: AppHandle, state: State<'_, App>, input: String) -> Result<Found, Failure> {
    let cancel = CancellationToken::new();
    // Only the latest question matters.
    std::mem::replace(&mut state.lock().looking, cancel.clone()).cancel();
    // Linux without a configured download folder still has a home folder.
    let downloads = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
        .map_err(|_| Failure::plain("Couldn't find your Downloads folder."))?;
    zs_app::look(&input, &downloads, cancel).await
}

#[tauri::command]
async fn start(app: AppHandle, state: State<'_, App>, job: Job) -> Result<Done, Failure> {
    let cancel = CancellationToken::new();
    {
        let mut s = state.lock();
        if s.running.is_some() {
            return Err(Failure::plain("Something is already running."));
        }
        s.looking.cancel();
        s.running = Some(cancel.clone());
        s.result = None;
    }
    let progress = Arc::new(Progress::default());
    let ticker = {
        let (app, progress) = (app.clone(), progress.clone());
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let _ = app.emit("progress", progress.snapshot());
            }
        })
    };
    // On its own task, so that a crash in it is reported instead of hanging the window.
    let result = tauri::async_runtime::spawn(zs_app::run(job, cancel, progress))
        .await
        .unwrap_or_else(|_| Err(Failure::plain("ZipStream hit an internal error.")));
    ticker.abort();
    let mut s = state.lock();
    s.running = None;
    s.result = result.as_ref().ok().map(|done| done.folder.clone());
    result
}

#[tauri::command]
fn stop(state: State<'_, App>) {
    if let Some(cancel) = &state.lock().running {
        cancel.cancel();
    }
}

#[tauri::command]
async fn choose_file(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().blocking_pick_file()?;
    Some(picked.into_path().ok()?.to_string_lossy().into_owned())
}

#[tauri::command]
async fn choose_folder(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().blocking_pick_folder()?;
    Some(picked.into_path().ok()?.to_string_lossy().into_owned())
}

#[tauri::command]
async fn choose_destination(
    app: AppHandle,
    current: String,
    kind: Kind,
    action: Action,
) -> Option<String> {
    let mut dialog = app.dialog().file();
    if let Some(parent) = Path::new(&current).parent().filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(parent);
    }
    let picked = dialog.blocking_pick_folder()?.into_path().ok()?;
    Some(zs_app::place_in(&picked, &current, kind, action))
}

#[tauri::command]
fn open_result(app: AppHandle, state: State<'_, App>) -> Result<(), String> {
    let Some(folder) = state.lock().result.clone() else {
        return Ok(());
    };
    app.opener()
        .open_path(folder.to_string_lossy(), None::<&str>)
        .map_err(|e| format!("Couldn't open the folder: {e}"))
}

/// A file dragged onto the program's icon, or given on the command line.
#[tauri::command]
fn initial_input() -> Option<String> {
    let arg = std::env::args_os().nth(1)?.to_string_lossy().into_owned();
    (!arg.starts_with('-')).then_some(arg)
}

fn main() {
    zs_app::init();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![
            look,
            start,
            stop,
            choose_file,
            choose_folder,
            choose_destination,
            open_result,
            initial_input
        ])
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            let Some(cancel) = window.state::<App>().lock().running.clone() else {
                return;
            };
            // Let the run stop and tidy up first, but never keep the window for long.
            api.prevent_close();
            cancel.cancel();
            let window = window.clone();
            tauri::async_runtime::spawn(async move {
                for _ in 0..60 {
                    if window.state::<App>().lock().running.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let _ = window.destroy();
            });
        })
        .run(tauri::generate_context!())
        .expect("could not start the ZipStream window");
}
