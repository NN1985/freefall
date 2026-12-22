use anyhow::Result;
use clap::Parser;
use freefall::{
    auth,
    backend::Backend,
    options::{Options, Transport},
    protocol::{self, Trace},
};
#[allow(unused_imports)]
use freefall::{eprint, eprintln, print, println};
use std::{io::IsTerminal, process::ExitCode};

async fn run_async(opts: Options) -> Result<()> {
    if opts.reset_task_memory {
        let scope = if opts.mode == freefall::options::Mode::Sandbox {
            "sandbox"
        } else {
            "desktop"
        };
        if protocol::reset_task_memory(&opts).await? {
            println!("Removed local {scope} task memory for the selected account.");
        } else {
            println!("No local {scope} task memory found for the selected account.");
            if opts.mode == freefall::options::Mode::Sandbox {
                println!("Use --mode linux or --mode windows to clear desktop task memory.");
            }
        }
        return Ok(());
    }
    if opts.login {
        return auth::login_for(&opts.accounts).await;
    }
    if opts.check_update {
        return freefall::update::run_cli_check_update().await;
    }
    if opts.update {
        return freefall::update::run_cli_update().await;
    }
    if opts.install_gnome_extension {
        return freefall::gnome_overlay::install_extension().await;
    }
    if opts.probe {
        return protocol::probe_for(&opts.accounts).await;
    }
    if opts.demo {
        return freefall::demo::run(&opts).await;
    }
    let interactive_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if opts.wake_word_enabled() {
        auth::ensure_cli_auth(&opts.accounts, interactive_tty).await?;
        return freefall::wake::run_headless(opts).await;
    }
    let trace = Trace::open(opts.trace.as_deref())?;
    let backend = Backend::open(&opts).await?;
    match opts.transport() {
        Transport::Rust => freefall::native::run(&opts, backend, trace).await,
        Transport::Chrome => {
            if interactive_tty {
                auth::ensure_cli_auth(&opts.accounts, true).await?;
            }
            freefall::browser::run(opts, backend, trace).await
        }
    }
}

fn run(mut opts: Options) -> Result<()> {
    #[cfg(target_os = "linux")]
    if opts.list_displays {
        return freefall::backend::list_x11_displays();
    }
    #[cfg(windows)]
    if opts.list_displays {
        return freefall::backend::list_windows_displays();
    }
    opts.load_session_config()?;
    opts.validate()?;
    if !(opts.demo
        || opts.print_context
        || opts.install_gnome_extension
        || opts.check_update
        || opts.update)
    {
        opts.accounts = auth::Accounts::load(opts.account.as_deref(), opts.login)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?;
    if opts.print_context {
        let backend = runtime.block_on(Backend::open(&opts))?;
        let session = runtime.block_on(backend.screen.prepare_session(&opts, &backend.capture))?;
        println!("{}", session["context"].as_str().unwrap_or_default());
        Ok(())
    } else if opts.bar {
        freefall::bar::run(opts, runtime.handle().clone())
    } else {
        runtime.block_on(run_async(opts))
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    enable_windows_dpi_awareness();

    #[cfg(windows)]
    let desktop_launch = windows_desktop_launch();
    #[cfg(not(windows))]
    let desktop_launch = false;

    let opts = if desktop_launch {
        Options::parse_from(["freefall", "--mode", "windows", "--bar"])
    } else {
        Options::parse()
    };
    if opts.mirror_window {
        return match freefall::mirror::run_window() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("freefall: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    if opts.bar {
        freefall::output::enable_bar_mode();
    }
    match run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            #[cfg(windows)]
            if desktop_launch {
                show_windows_startup_error(&e);
            }
            eprintln!("freefall: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(any(windows, test))]
fn is_desktop_launch(arg_count: usize, console_processes: u32) -> bool {
    // Explorer starts a console executable with its own console. An existing
    // shell shares its console with the child. Zero means the query failed.
    arg_count == 1 && console_processes == 1
}

#[cfg(windows)]
fn windows_desktop_launch() -> bool {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    let mut attached = [0; 2];
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 2) };
    if !is_desktop_launch(std::env::args_os().len(), count) {
        return false;
    }
    unsafe { FreeConsole() };
    true
}

#[test]
fn only_an_argument_free_private_console_opens_the_bar() {
    assert!(is_desktop_launch(1, 1));
    assert!(!is_desktop_launch(1, 0));
    assert!(!is_desktop_launch(1, 2));
    assert!(!is_desktop_launch(2, 1));
}

#[cfg(windows)]
fn show_windows_startup_error(error: &anyhow::Error) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};

    let title: Vec<_> = "Freefall".encode_utf16().chain([0]).collect();
    let message: Vec<_> = format!("{error:#}").encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(windows)]
fn enable_windows_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // Ensure xcap, enigo (GetSystemMetrics), and the Win32 layered overlay all
    // share physical pixel coordinates on scaled displays.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
