#![cfg(unix)]
//! Exercise real subprocess dispatch without changing the test runner's environment.
#[path = "../src/backend/input_fixture.rs"]
mod input_fixture;

use input_fixture::{isolated_on, linux_options, wayland_packets, wayland_worker};
use std::{env, fs, process::Command, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use freefall::{
    backend::{Backend, Capture},
    options::{self, Options},
    protocol::Trace,
    session::{self, Packet},
};
use serde_json::json;
use tokio::time::timeout;

#[test]
fn missing_display_fails_before_auth_or_signaling() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let trace = dir.path().join("trace.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
        .args(["--mode", "linux", "--no-overlay", "--trace"])
        .arg(&trace)
        .env_clear()
        .env("HOME", dir.path())
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("Wayland display required"), "{message}");
    assert!(fs::read_to_string(trace)?.is_empty());
    Ok(())
}

#[test]
fn missing_auth_fails_fast_with_freefall_login_hint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let trace = dir.path().join("trace.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
        .args(["--mode", "sandbox", "--trace"])
        .arg(&trace)
        .env_clear()
        .env("HOME", dir.path())
        .output()?;
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("Not signed in to Freefall"), "{message}");
    assert!(message.contains("Codex CLI is not required"), "{message}");
    assert!(message.contains("freefall --login"), "{message}");
    assert!(fs::read_to_string(trace)?.is_empty());
    Ok(())
}

fn isolated(test: &str, fixture: impl Future<Output = Result<()>>) -> Result<()> {
    isolated_on(test, "HYPRLAND_INSTANCE_SIGNATURE", fixture)
}

#[test]
fn android_capture_and_swipe() -> Result<()> {
    isolated("android_capture_and_swipe", async {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let mut device = Backend::open(&opts).await?;
        let tap = json!({"type":"computer.click","x":100,"y":200});
        assert!(device.execute(&tap).await.is_err());
        image::RgbaImage::from_pixel(270, 600, image::Rgba([200, 80, 5, 255]))
            .save("screen.png")?;
        let frame = image::load_from_memory(&device.capture.jpeg().await?)?.to_rgb8();
        assert_eq!(frame.dimensions(), (540, 1200));
        device.execute(&tap).await?;
        device
            .execute(&json!({"type":"computer.text","text":"screen timeout"}))
            .await?;
        device
            .execute(&json!({"type":"computer.press","key":"escape"}))
            .await?;
        let start = json!({"type":"computer.drag","button":"left"});
        let release = json!({"type":"computer.release"});
        device
            .execute(&json!({"type":"computer.move","x":460,"y":1010}))
            .await?;
        device.execute(&start).await?;
        for y in [850, 690, 530, 370] {
            device
                .execute(&json!({"type":"computer.move","y":{"absolute":y}}))
                .await?;
        }
        assert!(!fs::read_to_string("calls")?.contains("swipe"));
        device.execute(&release).await?;
        device.execute(&start).await?;
        device
            .execute(&json!({"type":"computer.move","x":150,"y":250}))
            .await?;
        device.reset().await?;
        device.execute(&release).await?;
        device
            .execute(&json!({"type":"computer.scroll","delta_y":-240}))
            .await?;
        device
            .execute(&json!({
                "type":"computer.drag", "from":{"x":200,"y":400}, "to":{"x":80,"y":300}
            }))
            .await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            concat!(
                "adb exec-out screencap -p\n",
                "adb shell input tap 50 100\n",
                "adb shell input text 'screen%stimeout'\n",
                "adb shell input keyevent 4\n",
                "adb shell input swipe 230 505 230 185 300\n",
                "adb shell input swipe 75 330 75 60 300\n",
                "adb shell input swipe 100 200 40 150 300\n"
            )
        );
        Ok(())
    })
}

#[test]
fn preview_reads_shortcuts_by_default_and_respects_opt_out() -> Result<()> {
    isolated(
        "preview_reads_shortcuts_by_default_and_respects_opt_out",
        async {
            let print_context = |args: &[&str]| -> Result<String> {
                let output = Command::new(env!("CARGO_BIN_EXE_freefall"))
                    .args([
                        "--mode",
                        "linux",
                        "--no-overlay",
                        "--print-context",
                        "--trace",
                        "trace",
                    ])
                    .args(args)
                    .output()?;
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!std::path::Path::new("trace").exists());
                Ok(String::from_utf8(output.stdout)?)
            };
            assert!(!print_context(&["--no-hyprland-bindings"])?.contains("Toggle scratchpad"));
            assert!(!fs::read_to_string("calls")?.contains("binds"));
            let preview = print_context(&[])?;
            assert!(preview.contains("cmd+option+t = Toggle scratchpad"));
            assert!(!preview.contains("private"));
            assert!(fs::read_to_string("calls")?.ends_with("hyprctl -j binds\n"));
            Ok(())
        },
    )
}

#[test]
fn only_exact_ready_actions_run_once_without_typing_or_faking_user_messages() -> Result<()> {
    isolated(
        "only_exact_ready_actions_run_once_without_typing_or_faking_user_messages",
        local_actions(),
    )
}

async fn local_actions() -> Result<()> {
    fs::write("config.json", json!({"actions":{
        "blue":{"description":"Visit the blue room","argv":["hyprctl","dispatch","fixed argument"]}
    }}).to_string())?;
    let mut opts = Options::parse_from([
        "freefall",
        "--mode",
        "linux",
        "--no-overlay",
        "--session-config",
        "config.json",
    ]);
    opts.load_session_config()?;
    let action = json!({"type":"computer.text","text":"@ff blue"});
    let mut desktop = Backend::open(&opts).await?;
    assert!(desktop.execute(&action).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("dispatch"));

    let sandbox = Backend::open(&Options::parse_from(["freefall", "--interactive"])).await?;
    desktop.renderer = sandbox.renderer;
    desktop.capture = sandbox.capture;
    desktop.screen = sandbox.screen;
    let clean = desktop.capture.jpeg().await?;
    let trace = Trace::default();
    let (session, events, mut peer) = session::pair(&opts, &trace, &desktop.capture);
    let driver = async {
        let event = |e: serde_json::Value| json!({"kind":"dc_recv","raw":e.to_string()});
        peer.incoming
            .send(event(json!({"type":"session.created"})))
            .await?;
        let Packet::Frame(_, delivered) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        delivered
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await?;
        let ready = json!({"op":"ready","command_id":"ok","command":action});
        peer.incoming.send(event(json!({"type":"computer.commands","updates":[
            {"op":"begin","command_id":"partial","command":action},
            {"op":"ready","command_id":"plain","command":{"type":"computer.text","text":"hello @ff blue"}},
            {"op":"ready","command_id":"bad","command":{"type":"computer.text","text":"@ff blue; more"}},
            {"op":"ready","command_id":"extra","command":{"type":"computer.text","text":"@ff blue\n"}},
            ready, ready
        ]}))).await?;
        loop {
            match peer.outgoing.recv().await.context("Missing results")? {
                Packet::Frame(_, delivered) => {
                    delivered
                        .transmit(async { Ok::<_, anyhow::Error>(()) })
                        .await?;
                }
                Packet::Json(packet) => {
                    assert_eq!(packet["event"]["type"], "computer.command.results");
                    let results = packet["event"]["results"].as_array().unwrap();
                    assert_eq!(
                        results
                            .iter()
                            .map(|r| r["status"].as_str().unwrap())
                            .collect::<Vec<_>>(),
                        ["succeeded", "failed", "failed", "succeeded"]
                    );
                    break;
                }
            }
        }
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;
        Ok::<(), anyhow::Error>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.run(&mut desktop, events), driver)
    })
    .await??;
    assert!(desktop.capture.jpeg().await? == clean);
    let calls = fs::read_to_string("calls")?;
    let dispatched: Vec<_> = calls
        .lines()
        .filter(|l| !l.contains("monitors") && *l != "hyprctl activewindow -j")
        .collect();
    assert_eq!(
        dispatched,
        [
            #[cfg(target_os = "linux")]
            "wtype -s 45 -- hello @ff bl",
            #[cfg(target_os = "linux")]
            "wtype -s 45 -- ue",
            #[cfg(not(target_os = "linux"))]
            "wtype -s 45 -- hello @ff blue",
            "hyprctl dispatch fixed argument"
        ]
    );
    Ok(())
}

#[test]
fn wayland_hold_requires_a_ready_worker() -> Result<()> {
    isolated_on("wayland_hold_requires_a_ready_worker", "SWAYSOCK", async {
        wayland_worker()?;
        let mut desktop = Backend::open(&linux_options()).await?;
        let hold = json!({"type":"computer.hold","key":"ctrl"});
        fs::write("fail-start", "")?;
        assert!(desktop.execute(&hold).await.is_err());
        assert!(desktop.modifiers().is_empty());
        fs::remove_file("fail-start")?;
        desktop.execute(&hold).await?;
        assert_eq!(desktop.modifiers(), ["ctrl"]);
        desktop.reset().await?;
        Ok(())
    })
}

#[test]
fn wayland_worker_exit_clears_acknowledged_modifiers_on_recovery() -> Result<()> {
    isolated_on(
        "wayland_worker_exit_clears_acknowledged_modifiers_on_recovery",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("exit-after-ok", "")?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hold","key":"shift"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("exit-after-ok")?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                .await?;
            desktop.reset().await?;
            assert_eq!(
                fs::read_to_string("output")?,
                "--output DP-2\n--output DP-2\n"
            );
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn wayland_failed_release_drops_worker_and_release_all_clears_state() -> Result<()> {
    isolated_on(
        "wayland_failed_release_drops_worker_and_release_all_clears_state",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release","key":"ctrl"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("reject")?;
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?.lines().count(), 3);
            assert_eq!(
                wayland_packets()?.last(),
                Some(&json!({"op":"press","code":38,"mods":0}))
            );
            Ok(())
        },
    )
}

#[test]
fn niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor() -> Result<()> {
    isolated_on(
        "niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click"}),
                json!({"type":"computer.drag"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.scroll","y":-80}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            let anchor = json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"});
            let down = json!({"op":"button","code":272,"down":true});
            let up = json!({"op":"button","code":272,"down":false});
            let scroll = json!({"op":"scroll","dx":0,"dy":2});
            assert_eq!(
                wayland_packets()?,
                [
                    &anchor, &down, &up, &anchor, &down, &up, &anchor, &down, &anchor, &scroll, &up
                ]
                .map(Clone::clone)
            );
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            Ok(())
        },
    )
}

#[test]
fn cancelled_wayland_requests_close_stdin_before_reuse_or_reset() -> Result<()> {
    isolated_on(
        "cancelled_wayland_requests_close_stdin_before_reuse_or_reset",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let ctrl = json!({"type":"computer.hold","key":"ctrl"});
            let left = json!({"type":"computer.hold","button":"left"});
            let press = json!({"type":"computer.press","key":"l"});

            fs::write("block-ready", "")?;
            cancel_blocked(&mut desktop, &ctrl).await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            fs::remove_file("block-ready")?;

            for reset in [false, true] {
                desktop.execute(&ctrl).await?;
                desktop.execute(&left).await?;
                fs::write("block-input", "")?;
                cancel_blocked(&mut desktop, &press).await?;
                fs::remove_file("block-input")?;
                if !reset {
                    fs::write("command-error", "")?;
                    desktop.execute(&press).await?;
                    fs::remove_file("command-error")?;
                }
                desktop.reset().await?;
                assert!(desktop.modifiers().is_empty());
            }
            assert_eq!(fs::read_to_string("stopped")?, "eof\neof\neof\neof\n");
            assert_eq!(fs::read_to_string("output")?.lines().count(), 4);
            let held = json!({"op":"modifiers","mods":4});
            let down = json!({"op":"button","down":true,"code":272});
            let chord = json!({"op":"press","code":38,"mods":4});
            let plain = json!({"op":"press","code":38,"mods":0});
            assert_eq!(
                wayland_packets()?,
                [&held, &down, &chord, &plain, &held, &down, &chord].map(Clone::clone)
            );
            Ok(())
        },
    )
}

async fn cancel_blocked(desktop: &mut Backend, cmd: &serde_json::Value) -> Result<()> {
    tokio::select! {
        result = desktop.execute(cmd) => anyhow::bail!("request finished before cancellation: {result:?}"),
        () = async {
            while !std::path::Path::new("blocked").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => Ok(fs::remove_file("blocked")?),
    }
}

#[test]
fn cancelled_button_without_ack_can_still_latch_unconfirmed() -> Result<()> {
    isolated_on(
        "cancelled_button_without_ack_can_still_latch_unconfirmed",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("block-input", "")?;
            let down = json!({"type":"computer.hold","button":"left"});
            cancel_blocked(&mut desktop, &down).await?;
            fs::write("fail-stop", "")?;
            let reason = "Wayland input release was not confirmed";
            assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
            assert_eq!(
                desktop.execute(&down).await.unwrap_err().to_string(),
                reason
            );
            assert_eq!(wayland_packets()?.len(), 1);
            Ok(())
        },
    )
}

#[test]
fn unconfirmed_sway_release_reports_held_modifiers_before_session_exit() -> Result<()> {
    isolated_on(
        "unconfirmed_sway_release_reports_held_modifiers_before_session_exit",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            desktop.capture = Backend::open(&Options::parse_from(["freefall"]))
                .await?
                .capture;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            fs::write("fail-stop", "")?;
            let trace = Trace::default();
            let (session, events, mut peer) = session::pair(&opts, &trace, &desktop.capture);
            let driver = async {
                let event = |e: serde_json::Value| json!({"kind":"dc_recv","raw":e.to_string()});
                peer.incoming
                    .send(event(json!({"type":"session.created"})))
                    .await?;
                let Packet::Frame(_, delivery) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                peer.incoming
                    .send(event(json!({"type":"computer.commands","updates":[{
                        "op":"ready","command_id":"release","command":{"type":"computer.release"}
                    }]})))
                    .await?;
                let mut results = Vec::new();
                while let Some(packet) = peer.outgoing.recv().await {
                    if let Packet::Json(message) = packet {
                        results.push(message["event"].clone());
                    }
                }
                Ok::<_, anyhow::Error>(results)
            };
            let (result, replies) = timeout(Duration::from_secs(5), async {
                tokio::join!(session.run(&mut desktop, events), driver)
            })
            .await?;
            assert_eq!(
                result.unwrap_err().to_string(),
                "Wayland input release was not confirmed"
            );
            let replies = replies?;
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0]["type"], "computer.command.results");
            assert_eq!(replies[0]["held_modifiers"], json!(["ctrl"]));
            assert_eq!(replies[0]["results"][0]["status"], "failed");
            Ok(())
        },
    )
}

#[test]
fn niri_context_describes_launcher_without_workspace_hotkeys() -> Result<()> {
    isolated_on(
        "niri_context_describes_launcher_without_workspace_hotkeys",
        "NIRI_SOCKET",
        async {
            fs::write("focus", r#"{"name":"DP-1","logical":null}"#)?;
            let opts = linux_options();
            let desktop = Backend::open(&opts).await?;
            let session = desktop
                .screen
                .prepare_session(&opts, &desktop.capture)
                .await?;
            let context = session["context"].as_str().unwrap();
            for phrase in ["Ctrl", "hotkey spotlight"] {
                assert!(context.contains(phrase), "{context}");
            }
            assert!(!context.contains("Super"));
            assert!(!context.contains("space_left") && !context.contains("space_right"));
            assert!(!context.contains("Displays:"));
            assert_eq!(
                fs::read_to_string("calls")?,
                "niri msg -j focused-output\nniri msg -j outputs\nniri msg -j outputs\n"
            );
            Ok(())
        },
    )
}

#[test]
fn niri_focus_errors_do_not_select_another_output() -> Result<()> {
    isolated_on(
        "niri_focus_errors_do_not_select_another_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            for (file, contents) in [
                ("focus", "{"),
                ("focus", "{}"),
                ("focus", r#"{"logical":null}"#),
                ("focus", r#"{"name":"","logical":null}"#),
                (
                    "focus",
                    r#"{"name":"DP-1","logical":[0,0,1920,1080,"Normal"]}"#,
                ),
                ("fail-focus", ""),
            ] {
                fs::write(file, contents)?;
                fs::write("calls", "")?;
                assert!(Backend::open(&linux_options()).await.is_err());
                assert_eq!(fs::read_to_string("calls")?, "niri msg -j focused-output\n");
                assert!(!std::path::Path::new("output").exists());
            }
            Ok(())
        },
    )
}

async fn verify_dp2_capture(capture: &Capture) -> Result<()> {
    image::RgbImage::new(1280, 720).save("screen.jpg")?;
    assert_eq!(capture.jpeg().await?, fs::read("screen.jpg")?);
    Ok(())
}

async fn assert_capture_stopped(capture: &Capture) -> Result<()> {
    assert_eq!(
        capture.jpeg().await.unwrap_err().to_string(),
        "Display unavailable"
    );
    let calls = fs::read_to_string("calls")?;
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("grim "))
            .collect::<Vec<_>>(),
        ["grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -"]
    );
    Ok(())
}

#[test]
fn niri_action_waits_for_release_and_refuses_unconfirmed_shutdown() -> Result<()> {
    isolated_on(
        "niri_action_waits_for_release_and_refuses_unconfirmed_shutdown",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let opts = input_fixture::niri_action_options()?;
            fs::write(
                "focus",
                r#"{"name":"DP-2","logical":{"x":-2560,"y":0,"width":2560,"height":1440,"transform":"Flipped180"}}"#,
            )?;
            fs::write("require-eof", "")?;
            let action = json!({"type":"computer.text","text":"@ff next"});
            for fault in ["fail-stop", "signal", "stall", "command-error"] {
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                verify_dp2_capture(&desktop.capture).await?;
                desktop.renderer = Backend::open(&Options::parse_from(["freefall"]))
                    .await?
                    .renderer;
                desktop
                    .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                    .await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("stopped", "")?;
                fs::write(fault, "")?;
                let result = desktop.execute(&action).await;
                fs::remove_file(fault)?;
                if fault == "command-error" {
                    result?;
                    assert!(desktop.modifiers().is_empty());
                    assert!(fs::read_to_string("calls")?.contains("focus-monitor-next"));
                    desktop.reset().await?;
                } else {
                    let reason = "Wayland input release was not confirmed";
                    assert_eq!(result.unwrap_err().to_string(), reason);
                    assert_capture_stopped(&desktop.capture).await?;
                    assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
                    for command in [&action, &json!({"type":"computer.press","key":"l"})] {
                        assert_eq!(
                            desktop.execute(command).await.unwrap_err().to_string(),
                            reason
                        );
                    }
                    assert_eq!(desktop.modifiers(), ["ctrl"]);
                    assert!(!fs::read_to_string("calls")?.contains("focus-monitor-next"));
                }
            }
            Ok(())
        },
    )
}

#[test]
fn niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input() -> Result<()> {
    isolated_on(
        "niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let action = json!({
                "description":"Focus a monitor",
                "argv":["niri","msg","action","focus-monitor-next"]
            });
            fs::write(
                "config.json",
                json!({"actions":{"custom":action}}).to_string(),
            )?;
            let mut opts = linux_options();
            opts.session_config = Some("config.json".into());
            opts.load_session_config()?;
            for (focus, expected) in [
                ("null", "Missing Niri output name"),
                (
                    r#"{"name":"disabled","logical":null}"#,
                    "Focused Niri output is disabled",
                ),
                (
                    r#"{"name":"DP-3","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}}"#,
                    "Sandbox has no Wayland output",
                ),
            ] {
                fs::write("focus", "null")?;
                fs::write("stopped", "")?;
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                let sandbox = Backend::open(&Options::parse_from(["freefall"])).await?;
                desktop.renderer = sandbox.renderer;
                let capture = desktop.capture.clone();
                verify_dp2_capture(&capture).await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("focus", focus)?;
                let err = desktop
                    .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains(expected), "{err:#}");
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_capture_stopped(&capture).await?;
                let calls = fs::read_to_string("calls")?;
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                        .await
                        .is_err()
                );
                assert_eq!(fs::read_to_string("calls")?, calls);
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.click"}))
                        .await
                        .is_err()
                );
            }
            Ok(())
        },
    )
}

#[test]
fn niri_capture_and_input_share_the_enabled_output() -> Result<()> {
    isolated_on(
        "niri_capture_and_input_share_the_enabled_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            verify_dp2_capture(&desktop.capture).await?;
            for cmd in [
                json!({"type":"computer.click","x":41,"y":67}),
                json!({"type":"computer.hold","key":"ctrl"}),
                json!({"type":"computer.scroll","delta_y":-80}),
                json!({"type":"computer.press","key":"l"}),
                json!({"type":"computer.release"}),
                json!({"type":"computer.text","text":"hello"}),
                json!({"type":"computer.inspect"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets,
                [
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                    json!({"op":"press","code":38,"mods":4}),
                    json!({"op":"modifiers","mods":0}),
                ]
            );
            assert_eq!(
                fs::read_to_string("calls")?,
                concat!(
                    "niri msg -j focused-output\n",
                    "niri msg -j outputs\n",
                    "grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -\n",
                    "wtype -s 45 -- hello\n",
                    "niri msg -j focused-window\n",
                    "niri msg action focus-workspace-up\n",
                    "niri msg action focus-workspace-down\n",
                )
            );
            Ok(())
        },
    )
}

async fn move_after_failed_drag_motion() -> Result<()> {
    let mut desktop = Backend::open(&linux_options()).await?;
    desktop.execute(&json!({"type":"computer.drag"})).await?;
    let err = desktop
        .execute(&json!({"type":"computer.move","x":{"bogus":12}}))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Invalid cursor coordinate");
    desktop
        .execute(&json!({"type":"computer.move","x":41,"y":67}))
        .await?;
    desktop.reset().await
}

#[test]
fn sway_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated_on(
        "sway_failed_move_releases_drag_before_next_move",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            move_after_failed_drag_motion().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Normal"}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_move_releases_drag_before_next_move",
        async {
            move_after_failed_drag_motion().await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                "hyprctl dispatch movecursor 82 134\n",
            )));
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_scroll_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_scroll_releases_drag_before_next_move",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop.execute(&json!({"type":"computer.drag"})).await?;
            fs::write("fail-scroll", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                    .await
                    .is_err()
            );
            desktop
                .execute(&json!({"type":"computer.move","x":41,"y":67}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool mousemove -w -- 0 -2\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                "hyprctl dispatch movecursor 82 134\n",
            )));
            desktop.reset().await
        },
    )
}

#[test]
fn hyprland_release_all_clears_modifiers_even_if_button_up_fails() -> Result<()> {
    isolated(
        "hyprland_release_all_clears_modifiers_even_if_button_up_fails",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hold","button":"left"}))
                .await?;
            assert_eq!(desktop.modifiers(), ["ctrl"]);
            fs::write("fail-up", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            desktop
                .execute(&json!({"type":"computer.press","key":"w"}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with("wtype -s 45 -- w\n"));
            fs::remove_file("fail-up")?;
            desktop.reset().await
        },
    )
}

#[test]
fn failed_super_shortcut_releases_ydotool_holds() -> Result<()> {
    isolated("failed_super_shortcut_releases_ydotool_holds", async {
        let mut desktop = Backend::open(&linux_options()).await?;
        desktop
            .execute(&json!({"type":"computer.hold","button":"left"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.hold","key":"super"}))
            .await?;
        wayland_worker()?;
        fs::write("reject", "")?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await
                .is_err()
        );
        assert_eq!(desktop.modifiers(), ["super"]);
        desktop.reset().await?;
        assert!(desktop.modifiers().is_empty());
        assert!(
            fs::read_to_string("calls")?
                .ends_with("ydotool click 0x40\nfreefall-wayland\nydotool click 0x80\n")
        );
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_printable_text_uses_the_worker_without_external_typing_tools() -> Result<()> {
    isolated(
        "hyprland_printable_text_uses_the_worker_without_external_typing_tools",
        async {
            wayland_worker()?;
            fs::remove_file("wtype")?;
            fs::remove_file("ydotool")?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.text","text":"Yes @"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.press","character":"_"}))
                .await?;
            let press = |code, mods| json!({"op":"press","code":code,"mods":mods});
            assert_eq!(
                wayland_packets()?,
                [
                    press(21, 1),
                    press(18, 0),
                    press(31, 0),
                    press(57, 0),
                    press(3, 1),
                    press(12, 1)
                ]
            );
            desktop.reset().await
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_text_stops_on_focus_change_or_lost_ack() -> Result<()> {
    isolated("hyprland_text_stops_on_focus_change_or_lost_ack", async {
        wayland_worker()?;
        let mut desktop = Backend::open(&linux_options()).await?;
        let cmd = json!({"type":"computer.text","text":"abc"});
        fs::write("change-focus", "")?;
        assert!(
            desktop
                .execute(&cmd)
                .await
                .unwrap_err()
                .to_string()
                .contains("focus changed")
        );
        assert!(!std::path::Path::new("packets").exists());
        fs::remove_file("change-focus")?;
        fs::write("lose_ack", "")?;
        assert!(desktop.execute(&cmd).await.is_err());
        assert_eq!(wayland_packets()?.len(), 1);
        let calls = fs::read_to_string("calls")?;
        assert!(!calls.contains("wtype") && !calls.contains("ydotool"));
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_text_keeps_one_target_across_batches_and_controls() -> Result<()> {
    isolated(
        "hyprland_text_keeps_one_target_across_batches_and_controls",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("switch-after-press", "")?;
            for (text, sent, code) in [
                ("a\n".to_owned(), 1, 30),
                ("\tb".to_owned(), 1, 15),
                ("\r\n\t".to_owned(), 1, 28),
                ("a".repeat(41), 40, 30),
            ] {
                fs::write("active", r#"{"address":"0x1","xwayland":false}"#)?;
                fs::write("packets", "")?;
                let err = desktop
                    .execute(&json!({"type":"computer.text","text":text}))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("focus changed"), "{err:#}");
                assert_eq!(
                    wayland_packets()?,
                    vec![json!({"op":"press","code":code,"mods":0}); sent]
                );
            }
            desktop.reset().await
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_text_rejects_held_keys_even_for_controls() -> Result<()> {
    isolated("hyprland_text_rejects_held_keys_even_for_controls", async {
        wayland_worker()?;
        let mut desktop = Backend::open(&linux_options()).await?;
        for (key, text) in [("ctrl", "\n"), ("shift", "a"), ("w", "\t")] {
            desktop
                .execute(&json!({"type":"computer.hold","key":key}))
                .await?;
            let err = desktop
                .execute(&json!({"type":"computer.text","text":text}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Release held keys"), "{err:#}");
            desktop.execute(&json!({"type":"computer.release"})).await?;
        }
        assert!(wayland_packets()?.iter().all(|p| p["op"] != "press"));
        desktop.reset().await
    })
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_text_requires_verified_focus_without_replaying_via_fallbacks() -> Result<()> {
    isolated(
        "hyprland_text_requires_verified_focus_without_replaying_via_fallbacks",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for (window, text) in [
                (json!({}), "a"),
                (json!({"address":""}), "\t"),
                (json!({"address":"0x0","xwayland":false}), "é"),
                (json!({"address":"0x1","xwayland":true}), "é"),
                (json!({"address":"0x1","xwayland":true,"pid":42}), "é"),
            ] {
                fs::write("active", window.to_string())?;
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.text","text":text}))
                        .await
                        .is_err(),
                    "{window}"
                );
            }
            assert!(!std::path::Path::new("packets").exists());
            let calls = fs::read_to_string("calls")?;
            assert!(!calls.contains("wtype") && !calls.contains("ydotool"));
            desktop.reset().await
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_ydotool_stops_between_batches() -> Result<()> {
    isolated("hyprland_ydotool_stops_between_batches", async {
        fs::remove_file("wtype")?;
        fs::write("switch-after-type", "")?;
        let mut desktop = Backend::open(&linux_options()).await?;
        let err = desktop
            .execute(&json!({"type":"computer.text","text":"a".repeat(41)}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("focus changed"), "{err:#}");
        let calls = fs::read_to_string("calls")?;
        let typed = calls
            .lines()
            .filter(|l| l.starts_with("ydotool type"))
            .collect::<Vec<_>>();
        assert_eq!(
            typed,
            [format!("ydotool type --key-delay 1 -- {}", "a".repeat(40))]
        );
        Ok(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_launcher_text_never_targets_the_underlying_window() -> Result<()> {
    isolated(
        "hyprland_launcher_text_never_targets_the_underlying_window",
        async {
            fs::write("active", r#"{"address":"0x1","xwayland":true,"pid":42}"#)?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                .await?;
            let err = desktop
                .execute(&json!({"type":"computer.text","text":"é\nprivate"}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Launcher closed"), "{err:#}");
            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains("wtype -s 45 -- é\n"));
            assert!(calls.ends_with("ydotool key 28:1 28:0\n"));
            assert!(!calls.contains("private"));
            Ok(())
        },
    )
}

#[test]
fn umbriel_waits_for_the_separate_dms_launcher_window() -> Result<()> {
    isolated_on(
        "umbriel_waits_for_the_separate_dms_launcher_window",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            fs::write(
                "island",
                r#"{"launcherInputFocused":false,"launcherResultCount":0}"#,
            )?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let spotlight = json!({"type":"computer.hotkey","name":"spotlight"});
            let enter = json!({"type":"computer.press","key":"enter"});

            for namespace in ["dms:spotlight", "dms:launcher", "dms:app-launcher"] {
                fs::write(
                    "layers",
                    json!([{"namespace":namespace,"focused":true}]).to_string(),
                )?;
                desktop.execute(&spotlight).await?;
                desktop.execute(&enter).await?;
            }
            let sent = wayland_packets()?;
            assert_eq!(sent, vec![json!({"op":"press","code":28,"mods":0}); 3]);

            // With no island host DMS omits launcherInputFocused altogether.
            fs::write("island", r#"{"available":false,"launcherAvailable":false}"#)?;
            desktop.execute(&spotlight).await?;
            desktop.execute(&spotlight).await?;
            fs::write(
                "layers",
                r#"[{"namespace":"dms:spotlight","focused":false},{"namespace":"dms:spotlight:clickcatcher","focused":true}]"#,
            )?;
            for cmd in [
                enter.clone(),
                json!({"type":"computer.press","character":"\n"}),
                json!({"type":"computer.hold","key":"return"}),
                json!({"type":"computer.text","text":"private"}),
            ] {
                assert!(desktop.execute(&cmd).await.is_err(), "{cmd}");
            }
            assert!(!fs::read_to_string("calls")?.contains("private"));
            assert_eq!(wayland_packets()?, sent);

            desktop.reset().await?;
            desktop.execute(&enter).await?;
            assert_eq!(wayland_packets()?.len(), sent.len() + 1);
            desktop.reset().await?;
            Ok(())
        },
    )
}

#[test]
fn umbriel_launcher_rechecks_focus_after_search_and_stops_after_enter() -> Result<()> {
    isolated_on(
        "umbriel_launcher_rechecks_focus_after_search_and_stops_after_enter",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            fs::write("island", r#"{"launcherInputFocused":false}"#)?;
            let focused = r#"[{"namespace":"dms:spotlight","focused":true}]"#;
            fs::write("layers", focused)?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let spotlight = json!({"type":"computer.hotkey","name":"spotlight"});
            let enter = json!({"type":"computer.press","key":"return"});
            desktop.execute(&spotlight).await?;
            let (result, changed) = tokio::join!(desktop.execute(&enter), async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                fs::write("layers", "[]")
            });
            changed?;
            assert!(result.is_err());
            assert!(!std::path::Path::new("packets").exists());

            fs::write("layers", focused)?;
            desktop.execute(&spotlight).await?;
            let err = desktop
                .execute(&json!({"type":"computer.text","text":"editor\nprivate"}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Launcher closed"), "{err:#}");
            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains("wtype -s 45 -- editor\n"));
            assert!(!calls.contains("private"));
            assert_eq!(
                wayland_packets()?,
                [json!({"op":"press","code":28,"mods":0})]
            );

            desktop.execute(&spotlight).await?;
            desktop
                .execute(&json!({"type":"computer.press","key":"esc"}))
                .await?;
            fs::write("layers", "[]")?;
            desktop.execute(&enter).await?;
            desktop.reset().await?;
            Ok(())
        },
    )
}

#[test]
fn umbriel_launcher_does_not_stack_fallbacks_or_keep_stale_dms_state() -> Result<()> {
    isolated_on(
        "umbriel_launcher_does_not_stack_fallbacks_or_keep_stale_dms_state",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let spotlight = json!({"type":"computer.hotkey","name":"spotlight"});
            let enter = json!({"type":"computer.press","key":"enter"});
            fs::write("island", r#"{"available":false}"#)?;
            fs::write("layers", "[]")?;
            assert!(desktop.execute(&spotlight).await.is_err());
            fs::write("layers", r#"{"focused":true,"namespace":"dms:launcher"}"#)?;
            assert!(desktop.execute(&spotlight).await.is_err());
            fs::write("fail-layers", "")?;
            assert!(desktop.execute(&spotlight).await.is_err());
            let calls = fs::read_to_string("calls")?;
            assert_eq!(calls.matches("dms ipc call launcher close\n").count(), 3);
            assert!(!calls.contains("noctalia"));

            // An island needs no layers query and must not switch targets on Enter.
            fs::remove_file("island")?;
            desktop.execute(&spotlight).await?;
            desktop.execute(&enter).await?;
            desktop.execute(&spotlight).await?;
            fs::remove_file("fail-layers")?;
            fs::write("layers", r#"[{"namespace":"dms:launcher","focused":true}]"#)?;
            fs::write("island", r#"{"launcherInputFocused":false}"#)?;
            assert!(desktop.execute(&enter).await.is_err());

            // A fresh request can switch to Noctalia even after a refused Enter.
            fs::write("fail-dms", "")?;
            desktop.execute(&spotlight).await?;
            desktop.execute(&enter).await?;
            fs::remove_file("dms")?;
            desktop.execute(&spotlight).await?;
            desktop.execute(&enter).await?;
            assert_eq!(
                fs::read_to_string("calls")?
                    .matches("noctalia msg panel-open launcher\n")
                    .count(),
                2
            );
            desktop.reset().await?;
            Ok(())
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
fn hyprland_unicode_chunks_preserve_utf8_boundaries() -> Result<()> {
    isolated("hyprland_unicode_chunks_preserve_utf8_boundaries", async {
        wayland_worker()?;
        let mut desktop = Backend::open(&linux_options()).await?;
        desktop
            .execute(&json!({"type":"computer.text","text":"01234567890é—€"}))
            .await?;
        let calls = fs::read_to_string("calls")?;
        assert_eq!(
            calls
                .lines()
                .filter(|l| l.starts_with("wtype "))
                .collect::<Vec<_>>(),
            ["wtype -s 45 -- 01234567890é", "wtype -s 45 -- —€"]
        );
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotoold() -> Result<()> {
    isolated("hyprland_without_ydotoold", async {
        wayland_worker()?;
        // The fixture sets YDOTOOL_SOCKET to a nonexistent path.
        fs::write("ydotool", "#!/bin/sh\necho ydotool >> calls\nexit 2\n")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.click","x":20,"y":30}),
            json!({"type":"computer.hold","key":"shift"}),
            json!({"type":"computer.click","button":"right"}),
            json!({"type":"computer.release"}),
            json!({"type":"computer.scroll","dy":-40}),
            json!({"type":"computer.hotkey","keys":["ctrl","l"]}),
            json!({"type":"computer.drag","button":"left"}),
        ] {
            desktop.execute(&cmd).await?;
        }
        // A cancelled drag must release its button on the same device.
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":20,"y":30,"width":1720,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
                json!({"op":"modifiers","mods":1}),
                json!({"op":"button","code":273,"down":true}),
                json!({"op":"button","code":273,"down":false}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"scroll","dx":0,"dy":1}),
                json!({"op":"press","code":38,"mods":4}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        let calls = fs::read_to_string("calls")?;
        assert!(calls.contains(concat!(
            "freefall-wayland\n",
            "hyprctl dispatch hl.dsp.cursor.move({x=40,y=60})\n",
            "hyprctl dispatch movecursor 40 60",
        )));
        assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
        assert!(!calls.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_lua_dispatch_keeps_hl_dsp_without_legacy_fallback() -> Result<()> {
    isolated(
        "hyprland_lua_dispatch_keeps_hl_dsp_without_legacy_fallback",
        async {
            wayland_worker()?;
            fs::write("lua-dispatch", "")?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click","x":20,"y":30}),
                json!({"type":"computer.hotkey","name":"show_desktop"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }

            // A Lua action warning/error must surface the Lua diagnostic and keep
            // `legacy_dispatch` disabled for subsequent commands.
            fs::write("lua-dispatch-reply", "warning: Bad special workspace\n")?;
            let err = desktop
                .execute(&json!({"type":"computer.hotkey","name":"show_desktop"}))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("warning: Bad special workspace"),
                "{err:#}"
            );
            fs::remove_file("lua-dispatch-reply")?;
            desktop
                .execute(&json!({"type":"computer.move","x":50,"y":90}))
                .await?;
            desktop.reset().await?;

            assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"move","x":20,"y":30,"width":1720,"height":720,"transform":"Normal"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"move","x":50,"y":90,"width":1720,"height":720,"transform":"Normal"}),
                ]
            );
            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains(concat!(
                "freefall-wayland\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=40,y=60})\n",
                "hyprctl dispatch hl.dsp.workspace.toggle_special()\n",
                "hyprctl dispatch hl.dsp.focus({workspace=\"e-1\"})\n",
                "hyprctl dispatch hl.dsp.focus({workspace=\"e+1\"})\n",
            )));
            assert!(calls.ends_with("hyprctl dispatch hl.dsp.cursor.move({x=100,y=180})\n"));
            assert!(!calls.contains("movecursor"));
            assert!(!calls.contains("workspace e-1"));
            Ok(())
        },
    )
}

#[test]
fn hyprland_hyprlang_hotkeys_fall_back_once() -> Result<()> {
    isolated("hyprland_hyprlang_hotkeys_fall_back_once", async {
        let mut desktop = Backend::open(&linux_options()).await?;
        for name in ["show_desktop", "space_left", "space_right"] {
            desktop
                .execute(&json!({"type":"computer.hotkey","name":name}))
                .await?;
        }
        desktop.reset().await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            concat!(
                "hyprctl monitors -j\n",
                "hyprctl dispatch hl.dsp.workspace.toggle_special()\n",
                "hyprctl dispatch togglespecialworkspace\n",
                "hyprctl dispatch workspace e-1\n",
                "hyprctl dispatch workspace e+1\n",
            )
        );
        Ok(())
    })
}

#[test]
fn hyprland_multi_monitor_scopes_virtual_pointer() -> Result<()> {
    isolated("hyprland_multi_monitor_scopes_virtual_pointer", async {
        wayland_worker()?;
        fs::write(
            "monitors",
            json!([
                {
                    "name": "DP-1",
                    "focused": false,
                    "x": -1920,
                    "y": 0,
                    "width": 1920,
                    "height": 1080,
                    "scale": 1.0,
                    "transform": 0
                },
                {
                    "name": "DP-2",
                    "focused": true,
                    "x": 0,
                    "y": 0,
                    "width": 3840,
                    "height": 2160,
                    "scale": 1.5,
                    "transform": 1
                }
            ])
            .to_string(),
        )?;

        // Focused monitor (scaled + rotated DP-2 -> logical 1440x2560, screen 406x720)
        // must bind freefall-wayland to DP-2 so motion_absolute maps onto DP-2's logical box.
        let mut focused = Backend::open(&linux_options()).await?;
        focused
            .execute(&json!({"type":"computer.click","x":203,"y":360}))
            .await?;
        focused.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":203,"y":360,"width":406,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor 720 1280\n"));

        // Explicit negative-offset monitor (DP-1 -> logical 1920x1080 at (-1920, 0), screen 1280x720)
        // must bind freefall-wayland to DP-1 and warp hyprctl into negative x coordinates.
        fs::write("output", "")?;
        fs::write("packets", "")?;
        fs::write("calls", "")?;
        let select_opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--no-overlay",
            "--monitors",
            "DP-1",
        ]);
        let mut selected = Backend::open(&select_opts).await?;
        selected
            .execute(&json!({"type":"computer.click","x":640,"y":360}))
            .await?;
        selected.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor -960 540\n"));

        // `--monitors all` spans the bounding box (-1920..1440, 0..2560) = 3360x2560 (screen 946x720)
        // and leaves freefall-wayland unbound so motion_absolute maps across the full desktop.
        fs::write("output", "")?;
        fs::write("packets", "")?;
        fs::write("calls", "")?;
        let all_opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--no-overlay",
            "--monitors",
            "all",
        ]);
        let mut all = Backend::open(&all_opts).await?;
        // The center maps to (-240, 1280), below the shorter DP-1.
        let gap = all
            .execute(&json!({"type":"computer.click","x":473,"y":360}))
            .await
            .unwrap_err();
        assert!(gap.to_string().contains("outside available"), "{gap:#}");
        assert!(!fs::read_to_string("calls")?.contains("dispatch"));
        all.execute(&json!({"type":"computer.click","x":473,"y":180}))
            .await?;
        all.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":473,"y":180,"width":946,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor -240 640\n"));
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotool_binary() -> Result<()> {
    isolated("hyprland_without_ydotool_binary", async {
        wayland_worker()?;
        fs::remove_file("ydotool")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(&json!({"type":"computer.click","button":"middle"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"button","code":274,"down":true}),
                json!({"op":"button","code":274,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_falls_back_only_before_input() -> Result<()> {
    isolated("hyprland_falls_back_only_before_input", async {
        let opts = linux_options();
        let click = json!({"type":"computer.click"});
        wayland_worker()?;
        fs::write(
            "freefall-wayland",
            "#!/bin/sh\necho unavailable >> calls\nexit 1\n",
        )?;
        let mut desktop = Backend::open(&opts).await?;
        desktop.execute(&click).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"w"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nunavailable\nydotool click 0x40\nydotool click 0x80\nydotool key 17:1\nydotool key 17:0\n"
        );

        // Once a press may have reached the compositor, never replay it via ydotool.
        fs::write("calls", "")?;
        wayland_worker()?;
        fs::write("lose_ack", "")?;
        // Reset allows a fresh handshake, even after using the fallback.
        assert!(desktop.execute(&click).await.is_err());
        fs::remove_file("freefall-wayland")?;
        assert!(desktop.execute(&click).await.is_err());
        desktop.reset().await?;
        fs::remove_file("lose_ack")?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"button","code":272,"down":true})]
        );
        assert!(!fs::read_to_string("calls")?.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_reports_missing_input_backends() -> Result<()> {
    isolated("hyprland_reports_missing_input_backends", async {
        fs::remove_file("ydotool")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        let err = desktop
            .execute(&json!({"type":"computer.click"}))
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("freefall-wayland") && message.contains("ydotoold"),
            "{err:#}"
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_character_until_release() -> Result<()> {
    isolated("hyprland_holds_character_until_release", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","character":"w"});
        desktop.execute(&hold).await?;
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.sleep","ms":1}))
            .await?;
        assert!(desktop.modifiers().is_empty());
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"key","code":17,"down":true})]
        );
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_cleans_up_held_keys() -> Result<()> {
    isolated("hyprland_cleans_up_held_keys", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","key":"W"});
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"d"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.execute(&json!({"type":"computer.release"})).await?;
        desktop.execute(&hold).await?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.hold","key":"invalid"}))
                .await
                .is_err()
        );
        desktop.execute(&hold).await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":32,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":32,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_arrows_separately_from_mouse_buttons() -> Result<()> {
    isolated(
        "hyprland_holds_arrows_separately_from_mouse_buttons",
        async {
            wayland_worker()?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            for cmd in [
                json!({"type":"computer.hold","key":"left"}),
                json!({"type":"computer.hold","key":"","character":"w"}),
                json!({"type":"computer.release","key":"","character":"w"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.release","key":"left"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":105,"down":true}),
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"key","code":105,"down":false}),
                ]
            );
            assert!(!fs::read_to_string("calls")?.contains("ydotool"));
            Ok(())
        },
    )
}

#[test]
fn hyprland_retries_failed_holds_after_worker_recovery() -> Result<()> {
    isolated(
        "hyprland_retries_failed_holds_after_worker_recovery",
        async {
            fs::remove_file("ydotool")?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            let hold = json!({"type":"computer.hold","character":"w"});
            assert!(desktop.execute(&hold).await.is_err());
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await?;
            wayland_worker()?;
            fs::write(
                "freefall-wayland",
                "#!/bin/sh\necho ready\nread -r packet\nexit 1\n",
            )?;
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await?;
            wayland_worker()?;
            desktop.execute(&hold).await?;
            desktop.reset().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_super_shortcuts_use_physical_keys() -> Result<()> {
    isolated("hyprland_super_shortcuts_use_physical_keys", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.hold","key":"cmd"}),
            json!({"type":"computer.press","character":"3"}),
            json!({"type":"computer.release","key":"command"}),
            json!({"type":"computer.hotkey","keys":["super","shift","enter"]}),
            json!({"type":"computer.hotkey","keys":["cmd","option","t"]}),
            json!({"type":"computer.hotkey","keys":["cmd","ctrl","option","f12"]}),
            json!({"type":"computer.hotkey","keys":["ctrl","alt","f1"]}),
        ] {
            desktop.execute(&cmd).await?;
        }
        assert!(desktop.modifiers().is_empty());
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"modifiers","mods":64}),
                json!({"op":"press","mods":64,"code":4}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"press","mods":65,"code":28}),
                json!({"op":"press","mods":72,"code":20}),
                json!({"op":"press","mods":76,"code":88}),
                json!({"op":"press","mods":12,"code":59}),
            ]
        );
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nfreefall-wayland\n"
        );
        Ok(())
    })
}

#[test]
fn hyprland_input_and_cancellation() -> Result<()> {
    isolated("hyprland_input_and_cancellation", hyprland())
}

async fn hyprland() -> Result<()> {
    let mut desktop = Backend::open(&linux_options()).await?;
    for (x, y) in [(550, 330), (25, 40), (50, 90)] {
        desktop
            .execute(&json!({"type":"computer.move","x":{"absolute":x},"y":{"absolute":y}}))
            .await?;
    }
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains(concat!(
        "hyprctl dispatch hl.dsp.cursor.move({x=1100,y=660})\n",
        "hyprctl dispatch movecursor 1100 660\n",
    )));
    assert!(
        calls.ends_with("hyprctl dispatch movecursor 50 80\nhyprctl dispatch movecursor 100 180\n")
    );

    desktop
        .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.text","text":"Mousepad"}))
        .await?;
    fs::write("empty", "")?;
    let enter = json!({"type":"computer.press","key":"enter"});
    assert!(desktop.execute(&enter).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("ydotool"));
    fs::remove_file("empty")?;
    desktop.execute(&enter).await?;
    desktop
        .execute(&json!({"type":"computer.hold","key":"ctrl"}))
        .await?;
    assert_eq!(desktop.modifiers(), ["ctrl"]);
    desktop
        .execute(&json!({"type":"computer.press","character":"l"}))
        .await?;
    desktop.execute(&json!({"type":"computer.release"})).await?;
    assert!(desktop.modifiers().is_empty());

    desktop
        .execute(&json!({"type":"computer.text","text":"echo hi\r\n\t"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.drag","button":"left"}))
        .await?;
    let paste = json!({"type":"computer.text","text":"first\nsecond"});
    assert!(
        timeout(Duration::from_millis(250), desktop.execute(&paste))
            .await
            .is_err()
    );
    desktop.reset().await?;
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dms ipc call launcher open\ndms ipc call island status"));
    assert!(calls.contains("ydotool key 29:1 38:1 38:0 29:0"));
    let input_calls = calls.replace("hyprctl activewindow -j\n", "");
    assert!(
        input_calls
            .contains("wtype -s 45 -- echo hi\nydotool key 28:1 28:0\nydotool key 15:1 15:0")
    );
    assert!(
        input_calls.ends_with("ydotool click 0x40\nwtype -s 45 -- first\nydotool click 0x80\n")
    );
    Ok(())
}

#[test]
fn umbriel_input_capture_hotkeys_inspect_and_noctalia_launcher() -> Result<()> {
    isolated_on(
        "umbriel_input_capture_hotkeys_inspect_and_noctalia_launcher",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            image::RgbImage::from_pixel(1280, 720, image::Rgb([12, 34, 56])).save("screen.jpg")?;

            let mut desktop = Backend::open(&linux_options()).await?;
            assert_eq!(desktop.screen.width, 1280);
            assert_eq!(desktop.screen.height, 720);

            let frame = desktop.capture.jpeg().await?;
            assert_eq!(
                image::load_from_memory(&frame)?.to_rgb8().dimensions(),
                (1280, 720)
            );

            desktop
                .execute(&json!({"type":"computer.move","x":300,"y":200}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.click","button":"left"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-120}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"space_left"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"space_right"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"show_desktop"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                .await?;
            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains("dms ipc call launcher open\n"), "{calls}");
            assert!(!calls.contains("noctalia"), "{calls}");

            // Without a running DMS, Noctalia still opens the launcher.
            fs::write("fail-dms", "")?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                .await?;
            desktop.execute(&json!({"type":"computer.inspect"})).await?;

            fs::write("fail-noctalia", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                    .await
                    .is_err()
            );

            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets[0],
                json!({
                    "op":"move","x":300,"y":200,"width":1280,"height":720,"transform":"Normal"
                })
            );
            assert_eq!(packets[1], json!({"op":"button","code":272,"down":true}));
            assert_eq!(packets[2], json!({"op":"button","code":272,"down":false}));
            assert_eq!(packets[3], json!({"op":"scroll","dx":0,"dy":3}));

            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains("umbriel outputs --json\n"), "{calls}");
            assert!(
                calls.contains("grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -\n"),
                "{calls}"
            );
            assert!(
                calls.contains("umbriel msg workspace-previous\n"),
                "{calls}"
            );
            assert!(calls.contains("umbriel msg workspace-next\n"), "{calls}");
            assert!(
                calls.contains("umbriel msg workspace-toggle-show-desktop\n"),
                "{calls}"
            );
            assert!(
                calls.contains("noctalia msg panel-open launcher\n"),
                "{calls}"
            );
            assert!(calls.contains("umbriel focused-window --json\n"), "{calls}");
            assert!(!calls.contains("ydotool"), "{calls}");
            Ok(())
        },
    )
}

#[test]
fn umbriel_pointer_uses_the_output_transform() -> Result<()> {
    isolated_on(
        "umbriel_pointer_uses_the_output_transform",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            fs::write(
                "outputs",
                r#"[{"name":"eDP-1","enabled":true,"focused":true,"position":{"x":0,"y":0},"logical_size":{"width":1600,"height":1000},"transform":"180"}]"#,
            )?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.move","x":100,"y":672}))
                .await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output eDP-1\n");
            assert_eq!(
                wayland_packets()?[0],
                json!({"op":"move","x":100,"y":672,"width":1152,"height":720,"transform":"180"})
            );
            Ok(())
        },
    )
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires headless umbriel environment (umbriel, grim, wtype, mousepad, galculator, tesseract)"]
fn umbriel_headless_overlay_input_multimonitor_and_noctalia() -> Result<()> {
    use std::{
        io::Write as _,
        os::unix::fs::FileTypeExt,
        path::{Path, PathBuf},
        process::Stdio,
        time::Instant,
    };

    use image::{DynamicImage, GrayImage, ImageFormat, Luma, RgbImage, imageops};
    use serde_json::Value;

    const CHILD_ENV: &str = "FREEFALL_UMBRIEL_HEADLESS_CHILD";

    fn wait_for<T>(mut check: impl FnMut() -> Option<T>, desc: &str, secs: f64) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < deadline {
            if let Some(v) = check() {
                return Ok(v);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("{desc}")
    }

    fn find_socket(dir: &Path, pred: impl Fn(&str) -> bool) -> Option<PathBuf> {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            (pred(&name) && fs::metadata(&path).is_ok_and(|m| m.file_type().is_socket()))
                .then_some(path)
        })
    }

    fn cyan_count(img: &RgbImage, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
        let mut hits = 0;
        let x1 = x1.min(img.width());
        let y1 = y1.min(img.height());
        for y in y0..y1 {
            for x in x0..x1 {
                let [r, g, b] = img.get_pixel(x, y).0;
                if g.min(b).saturating_sub(r) > 110 {
                    hits += 1;
                }
            }
        }
        hits
    }

    fn ocr(img: &GrayImage, psm: &str) -> Result<String> {
        let w = img.width() + 20;
        let h = img.height() + 20;
        let mut padded = GrayImage::from_pixel(w, h, Luma([255]));
        imageops::overlay(&mut padded, img, 10, 10);
        let scaled = imageops::resize(&padded, w * 3, h * 3, imageops::FilterType::CatmullRom);
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageLuma8(scaled).write_to(&mut png, ImageFormat::Png)?;
        let mut child = Command::new("tesseract")
            .args(["stdin", "stdout", "--psm", psm])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning tesseract")?;
        child
            .stdin
            .take()
            .context("tesseract stdin")?
            .write_all(&png.into_inner())?;
        let out = child.wait_with_output()?;
        anyhow::ensure!(out.status.success(), "tesseract failed");
        Ok(String::from_utf8(out.stdout)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn umbriel_json(args: &[&str]) -> Option<Value> {
        let out = Command::new("umbriel").args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()
    }

    if env::var_os(CHILD_ENV).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                // 1. Verify --probe detects Umbriel and wlr-layer-shell
                let probe = Command::new(env!("CARGO_BIN_EXE_freefall"))
                    .arg("--probe")
                    .output()?;
                let probe_text = String::from_utf8_lossy(&probe.stdout);
                assert!(
                    probe_text.contains("Umbriel (Wayland)"),
                    "missing Umbriel display_mode:\n{probe_text}"
                );
                assert!(
                    probe_text.contains("UMBRIEL_SOCKET")
                        && probe_text.contains("set (matches WAYLAND_DISPLAY)"),
                    "missing UMBRIEL_SOCKET match:\n{probe_text}"
                );
                assert!(
                    probe_text.contains("wlr-layer-shell") && probe_text.contains("supported (v"),
                    "missing wlr-layer-shell:\n{probe_text}"
                );

                // 2. Open Backend with overlay enabled on HEADLESS-1
                let opts = Options::parse_from(["freefall", "--mode", "linux"]);
                let mut backend = Backend::open(&opts).await?;
                assert_eq!(backend.screen.width, 1280);
                assert_eq!(backend.screen.height, 720);
                assert!(backend.screen.ink, "wlr-layer-shell overlay must be active");
                assert!(backend.renderer.is_some());
                // Allow Umbriel's initial layer-surface fade-in animation to complete,
                // and dismiss Umbriel's first-run keybinds overlay via virtual keyboard.
                backend
                    .execute(&json!({"type": "computer.press", "key": "escape"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                // 3. Verify capture + overlay ink draw / hide / show / clear
                let box_cmd = json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "cyan",
                    "size": 6,
                    "points": ["156,288", "464,288", "464,436", "156,436", "156,288"],
                });
                let label_cmd = json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 28,
                    "points": ["160,210"],
                    "text": "UMBRIEL OK",
                });
                backend.execute(&box_cmd).await?;
                backend.execute(&label_cmd).await?;
                let _ = Command::new("umbriel").arg("settle").status();
                tokio::time::sleep(Duration::from_millis(200)).await;
                let drawn = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(drawn.dimensions(), (1280, 720));
                let total_cyan = cyan_count(&drawn, 0, 0, 1280, 720);
                let top_cyan = cyan_count(&drawn, 150, 280, 470, 296);
                let sample = drawn.get_pixel(300, 288).0;
                if top_cyan <= 200 {
                    eprintln!("layers: {:?}", umbriel_json(&["layers", "--json"]));
                    eprintln!("umbriel.log:\n{}", fs::read_to_string("umbriel.log").unwrap_or_default());
                }
                assert!(
                    top_cyan > 200,
                    "top edge of cyan overlay box missing (top_cyan={top_cyan}, total_cyan={total_cyan}, sample@300,288={sample:?})"
                );
                assert!(
                    cyan_count(&drawn, 150, 428, 470, 444) > 200,
                    "bottom edge of cyan overlay box missing"
                );
                assert!(
                    cyan_count(&drawn, 150, 200, 420, 260) > 100,
                    "cyan overlay label missing"
                );

                backend
                    .renderer
                    .as_ref()
                    .context("missing renderer")?
                    .set_visible(false)
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let hidden = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(
                    cyan_count(&hidden, 140, 190, 480, 460),
                    0,
                    "hidden overlay still visible"
                );

                backend
                    .renderer
                    .as_ref()
                    .context("missing renderer")?
                    .set_visible(true)
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let restored = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert!(
                    cyan_count(&restored, 150, 280, 470, 296) > 200,
                    "restored overlay box missing"
                );

                backend.execute(&json!({"type": "annotations.clear"})).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let cleared = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(
                    cyan_count(&cleared, 140, 190, 480, 460),
                    0,
                    "cleared overlay left cyan pixels"
                );

                // 4. Launch mousepad, test typing, drag-select replacement, Ctrl+Home, scroll
                let spawn_status = Command::new("umbriel")
                    .args(["msg", "spawn", "mousepad"])
                    .status()?;
                assert!(spawn_status.success(), "umbriel msg spawn mousepad failed");
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("org.xfce.mousepad")).then_some(())
                    },
                    "mousepad never focused in Umbriel",
                    6.0,
                )?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = Command::new("umbriel")
                    .args(["msg", "window-toggle-maximize"])
                    .status();
                tokio::time::sleep(Duration::from_millis(250)).await;
                backend.execute(&json!({"type": "computer.inspect"})).await?;
                backend
                    .execute(&json!({"type": "computer.text", "text": "Freefall is running"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let typed = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let read_mousepad_top = |frame: &RgbImage| -> Result<String> {
                    let cropped = imageops::crop_imm(frame, 10, 42, 220, 26).to_image();
                    let bin = GrayImage::from_fn(cropped.width(), cropped.height(), |x, y| {
                        let b = cropped.get_pixel(x, y).0[2];
                        Luma([if b < 128 { 0 } else { 255 }])
                    });
                    ocr(&bin, "7")
                };
                let typed_text = read_mousepad_top(&typed)?;
                assert!(
                    typed_text.contains("is running"),
                    "expected typed text in mousepad, OCR saw {typed_text:?}"
                );

                // Drag-select across the typed line via virtual pointer and replace it
                backend
                    .execute(&json!({"type": "computer.move", "x": 14, "y": 54}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.drag", "button": "left"}))
                    .await?;
                for x in [60, 120, 180, 260] {
                    backend
                        .execute(&json!({"type": "computer.move", "x": x, "y": 54}))
                        .await?;
                }
                backend.execute(&json!({"type": "computer.release"})).await?;
                backend
                    .execute(&json!({"type": "computer.text", "text": "Freefall is working"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let replaced = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let replaced_text = read_mousepad_top(&replaced)?;
                assert!(
                    replaced_text.contains("is working"),
                    "expected replaced text in mousepad, OCR saw {replaced_text:?}"
                );

                // Test scrolling down and back up
                let doc: String = (1..55).map(|n| format!("\nDocument line {n:02}")).collect();
                backend
                    .execute(&json!({"type": "computer.text", "text": doc}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.hold", "key": "ctrl"}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.press", "key": "home"}))
                    .await?;
                backend.execute(&json!({"type": "computer.release"})).await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let at_top = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    at_top.contains("is working"),
                    "Ctrl+Home did not return to top, OCR saw {at_top:?}"
                );
                // Move cursor inside mousepad text area and scroll down then up
                backend
                    .execute(&json!({"type": "computer.move", "x": 400, "y": 360}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.scroll", "dy": -240, "dx": 0}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(500)).await;
                let scrolled_down = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    !scrolled_down.contains("is working"),
                    "scroll down left editor at top, OCR saw {scrolled_down:?}"
                );
                backend
                    .execute(&json!({"type": "computer.scroll", "dy": 480, "dx": 0}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(600)).await;
                let scrolled_up = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    scrolled_up.contains("is working"),
                    "scroll up did not return to top, OCR saw {scrolled_up:?}"
                );

                // 5. Switch workspace via hotkey space_right, launch galculator, click THROUGH cyan ink!
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "space_right"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let calc_spawn = Command::new("umbriel")
                    .args(["msg", "spawn", "galculator"])
                    .status()?;
                assert!(calc_spawn.success(), "umbriel msg spawn galculator failed");
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("galculator")).then_some(())
                    },
                    "galculator never focused in Umbriel",
                    6.0,
                )?;
                tokio::time::sleep(Duration::from_millis(350)).await;
                // Make galculator fill the output so button coordinates are deterministic
                let _ = Command::new("umbriel")
                    .args(["msg", "window-toggle-maximize"])
                    .status();
                tokio::time::sleep(Duration::from_millis(250)).await;

                // Draw thick cyan ink over button '1' (x=130, y=550) and click right through it!
                backend
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 36,
                        "points": ["115,550", "145,550"],
                    }))
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let inked_calc =
                    image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert!(
                    cyan_count(&inked_calc, 120, 540, 140, 560) > 100,
                    "cyan ink over galculator button 1 missing"
                );
                backend
                    .execute(&json!({"type": "computer.move", "x": 130, "y": 550}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.click", "button": "left"}))
                    .await?;
                for ch in "7*6".chars() {
                    backend
                        .execute(&json!({"type": "computer.press", "character": ch.to_string()}))
                        .await?;
                }
                backend
                    .execute(&json!({"type": "computer.press", "key": "enter"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let calc_frame =
                    image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let calc_display = imageops::crop_imm(&calc_frame, 1100, 48, 165, 42).to_image();
                let calc_text = ocr(&DynamicImage::ImageRgb8(calc_display).to_luma8(), "7")?;
                assert!(
                    calc_text.contains("102"),
                    "expected click-through calculation 17*6=102, OCR saw {calc_text:?}"
                );
                backend.execute(&json!({"type": "annotations.clear"})).await?;

                // 6. Verify space_left returns to mousepad workspace and show_desktop runs cleanly
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "space_left"}))
                    .await?;
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("org.xfce.mousepad")).then_some(())
                    },
                    "space_left did not return to mousepad workspace",
                    4.0,
                )?;
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "show_desktop"}))
                    .await?;

                // 7. If noctalia is available, verify spotlight opens Noctalia launcher idempotently
                if options::executable("noctalia").is_some() {
                    let mut noctalia = Command::new("noctalia")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("spawning noctalia")?;
                    let _ = wait_for(
                        || {
                            Command::new("noctalia")
                                .args(["msg", "status"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status()
                                .ok()
                                .filter(|s| s.success())
                        },
                        "noctalia IPC never became ready",
                        8.0,
                    )?;
                    backend
                        .execute(&json!({"type": "computer.hotkey", "name": "spotlight"}))
                        .await?;
                    backend
                        .execute(&json!({"type": "computer.hotkey", "name": "spotlight"}))
                        .await?;
                    wait_for(
                        || {
                            let layers = umbriel_json(&["layers", "--json"])?;
                            layers
                                .as_array()?
                                .iter()
                                .any(|l| {
                                    l["namespace"].as_str() == Some("noctalia-panel")
                                        && l["focused"] == true
                                })
                                .then_some(())
                        },
                        "noctalia launcher panel never focused",
                        4.0,
                    )?;
                    let _ = Command::new("noctalia")
                        .args(["msg", "panel-close", "launcher"])
                        .status();
                    let _ = noctalia.kill();
                    let _ = noctalia.wait();
                }

                backend.reset().await?;
                drop(backend);

                // 8. Verify multi-monitor (--monitors all + --monitors VIRTUAL-2)
                let add_out = Command::new("umbriel")
                    .args(["output-create", "VIRTUAL-2", "1280x720"])
                    .status()?;
                assert!(add_out.success(), "umbriel output-create VIRTUAL-2 failed");
                wait_for(
                    || {
                        let outs = umbriel_json(&["outputs", "--json"])?;
                        (outs.as_array()?.len() == 2).then_some(())
                    },
                    "VIRTUAL-2 output never appeared",
                    4.0,
                )?;
                let all_opts =
                    Options::parse_from(["freefall", "--mode", "linux", "--monitors", "all"]);
                let mut multi = Backend::open(&all_opts).await?;
                assert_eq!(multi.screen.width, 2560);
                assert_eq!(multi.screen.height, 720);
                assert!(multi.screen.ink, "multi-output overlay must be active");
                tokio::time::sleep(Duration::from_millis(500)).await;
                multi
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 12,
                        "points": ["200,200", "320,200"],
                    }))
                    .await?;
                multi
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 12,
                        "points": ["1500,200", "1620,200"],
                    }))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let multi_frame =
                    image::load_from_memory(&multi.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(multi_frame.dimensions(), (2560, 720));
                assert!(
                    cyan_count(&multi_frame, 190, 185, 330, 215) > 200,
                    "cyan ink missing on first output"
                );
                assert!(
                    cyan_count(&multi_frame, 1490, 185, 1630, 215) > 200,
                    "cyan ink missing on second output (VIRTUAL-2)"
                );
                multi.reset().await?;
                drop(multi);

                let second_opts =
                    Options::parse_from(["freefall", "--mode", "linux", "--monitors", "VIRTUAL-2"]);
                let mut second = Backend::open(&second_opts).await?;
                assert_eq!(second.screen.width, 1280);
                assert_eq!(second.screen.height, 720);
                assert!(second.screen.ink);
                second.reset().await?;
                Ok(())
            });
    }

    let dir = tempfile::tempdir()?;
    let path_env = env::var("PATH").unwrap_or_default();
    let ld_env = env::var("LD_LIBRARY_PATH").unwrap_or_default();
    let dbus_addr = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let log = fs::File::create(dir.path().join("umbriel.log"))?;
    let log_err = log.try_clone()?;

    let mut umbriel_cmd = Command::new("umbriel");
    umbriel_cmd
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env("WLR_BACKENDS", "headless")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if !ld_env.is_empty() {
        umbriel_cmd.env("LD_LIBRARY_PATH", &ld_env);
    }
    if let Some(addr) = &dbus_addr {
        umbriel_cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
    }
    let mut server = umbriel_cmd.spawn().context("spawning headless umbriel")?;

    let result = (|| -> Result<()> {
        let wayland = wait_for(
            || find_socket(dir.path(), |n| n.starts_with("wayland-")),
            "headless umbriel created no Wayland socket",
            5.0,
        )?;
        let ipc = wait_for(
            || {
                find_socket(dir.path(), |n| {
                    n.starts_with("umbriel-") && n.ends_with(".sock")
                })
            },
            "headless umbriel created no IPC socket",
            5.0,
        )?;
        let wd = wayland
            .file_name()
            .context("wayland display name")?
            .to_string_lossy()
            .into_owned();

        let mut child = Command::new(env::current_exe()?);
        child
            .args([
                "--exact",
                "umbriel_headless_overlay_input_multimonitor_and_noctalia",
                "--ignored",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env_clear()
            .env(CHILD_ENV, "1")
            .env("PATH", &path_env)
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env("XDG_CACHE_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "umbriel")
            .env("WAYLAND_DISPLAY", &wd)
            .env("UMBRIEL_SOCKET", &ipc)
            .env("YDOTOOL_SOCKET", dir.path().join("blocked"));
        if !ld_env.is_empty() {
            child.env("LD_LIBRARY_PATH", &ld_env);
        }
        if let Some(addr) = &dbus_addr {
            child.env("DBUS_SESSION_BUS_ADDRESS", addr);
        }
        let status = child.status()?;
        anyhow::ensure!(status.success(), "headless umbriel child test failed");
        Ok(())
    })();

    let _ = server.kill();
    let _ = server.wait();
    result
}
