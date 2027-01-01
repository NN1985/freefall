# Set up Freefall on Android

Use this checklist for a new phone, an upgrade, or recovery after a reboot. It
covers **voice assistant mode** in Freefall 0.12.3 and later. For on-device
checks and installation by an agent, see [ADB runbook](#adb-runbook).

## First working session

You need Android 13 or later, a ChatGPT account with Skydive access, a working
network, a microphone, and [Shizuku](https://shizuku.rikka.app/download/). Root
is optional. Freefall opens a second Android display on the **same user
profile**. Apps on it can use your existing sign-ins and data. Support for
display creation, input and wake varies by phone and ROM.

1. **Install the signed Freefall app.** Use
   [the F-Droid repository](https://colonelpanic8.github.io/freefall/#fdroid) or
   download `freefall.apk` from
   [GitHub Releases](https://github.com/colonelpanic8/freefall/releases/latest).
   Update in place to keep your sign-in. The development app with a `.debug`
   suffix has separate settings and permissions.
   If Play Protect blocks it, see [Play Protect](#play-protect-blocks-the-install).
2. **Start Shizuku.** Install and open Shizuku. On an unrooted phone, use
   [wireless pairing](#start-shizuku-without-a-computer) below or the
   [USB instructions](#start-shizuku-over-adb). Check that Shizuku says it is
   running.
3. **Sign in.** In Freefall, choose **Sign in with device code** and follow the
   browser prompt. Keep the code private. Return to Freefall and tap **Settings
   → Voice assistant**. The **Voice assistant** button on the main screen starts
   a live session.
4. **Check Setup.** Confirm **Signed in to ChatGPT**. Under **Microphone**, tap
   **Allow** and grant access. Under **Shizuku**, tap **Set up** if needed and
   approve Freefall in Shizuku. A running Shizuku server and permission for this
   app are both required. **Virtual display** is checked on the first session.
5. **Set the gesture.** Under **Digital assistant**, tap **Choose**. In Android,
   select Freefall under **Apps → Default apps → Digital assistant app → Default
   digital assistant app**. On Pixel, check **System → Gestures → Press and hold
   the power button** and choose the assistant if you want that shortcut. Return
   to Freefall and verify **Freefall is your default assistant.**
   [Android assistant selection](https://support.google.com/pixelphone/answer/14554984)
   · [Pixel gestures](https://support.google.com/pixelphone/answer/7443425)
6. **Keep Hands-free virtual display on.** The gesture will use the separate
   display, live mic and spoken replies. From 0.12.6, virtual sessions start on
   a searchable Apps grid. Skydive sees the names and icons visible there.
   **Home** in the preview returns to Apps. Normal screen sharing has its own
   settings. For drawings and the floating controls on the main screen, allow
   **Display over other apps**. This permission is optional for the assistant
   card.
7. **Test unlocked first.** Check media volume and the Android text-to-speech
   engine. Invoke the gesture, wait for **Listening**, then say “Say ready
   without opening any apps.” Confirm a spoken reply. Tap **Mute**, verify
   **Unmute** appears, then **End**. **Hide** just dismisses the card. Each live
   session uses your account and sends audio and screen content to Skydive.

On 0.12.4 and later, listen for a rising chime when the assistant becomes ready
and a falling chime when the session ends. The on-screen status also works when
audio is muted.

## Play Protect blocks the install

In India and some other countries, Play Protect may block Freefall with “This app
can request access to sensitive data. This can increase the risk of identity
theft or financial fraud.” Google
[blocks apps](https://developers.google.com/android/play-protect/warning-dev-guidance)
that come from a browser, messaging app or file manager and declare certain
permissions. Freefall declares one of them, notification access, for its optional
notification features. The access stays off until you grant it in Android
settings.

Try installing through an app installer instead. Add
[the F-Droid repository](https://colonelpanic8.github.io/freefall/#fdroid) to the
F-Droid app, or add `https://github.com/colonelpanic8/freefall` to
[Obtainium](https://obtainium.imranr.dev). Google does not list app installers
among the blocked sources, but neither route has been confirmed on an affected
phone. Leave Play Protect on.

## Use the headphone button

From 0.12.6, Freefall handles Bluetooth voice commands. On Android 17 and
later, **Settings → Voice assistant → Bluetooth headset → Allow** grants
optional **Nearby devices** access. This lets Freefall acknowledge the voice
button press and request the mic on the paired headset. Freefall does not
scan for devices or pair them. Without that permission Freefall asks Android
to route audio, which can leave the phone mic active.

Android can remember the headphone button separately from the Power gesture.
With the phone unlocked, hold the headset's assistant button. If prompted,
select **Freefall** and tap **Always**. This starts a live session.
Wait for **Listening**, check the microphone and spoken reply, then tap
**End**. The same **Allow use while locked** setting applies to both shortcuts.

If another app opens without a prompt, clear that app's saved default for this
action in Android's app settings and try again. Some accessories use their
own assistant instead of sending a voice command to Android.

## Use a Wear OS watch

The watch app needs Wear OS 3 or later and a phone that already completes a
voice assistant session. The phone runs Skydive on its virtual display. Audio
comes from the watch, so the phone microphone stays off.

1. **Install the watch app.** Download `freefall-wear.apk` from the same
   [GitHub release](https://github.com/colonelpanic8/freefall/releases/latest)
   as the phone app and install it on the watch, for example with
   `adb -s WATCH install -r freefall-wear.apk`. It is not in the F-Droid
   repository. Wear OS connects the two apps only when both are release builds
   or both are `.debug` builds with the same signature.
2. **Add the complication.** Hold the watch face, tap **Edit**, choose a
   complication slot and select **Freefall → Ask Freefall**.
3. **Prepare the phone.** Keep Shizuku running. To use the watch while the phone
   is locked, turn on **Allow use while locked** after reading
   [what it allows](#choose-what-to-allow). Also allow **Unrestricted battery**.
   Android otherwise stops Freefall from starting in the background.
4. **Test it.** Tap the complication, grant the microphone and speak right away.
   The watch keeps what you say while the phone connects.

Tap anywhere on the dial to stop or resume listening. The speaker button switches
between spoken and text-only replies. A reply that arrives after you leave the
app becomes a watch notification. Leaving the app also stops the microphone, and
the phone ends an idle session after two minutes.

## Start Shizuku without a computer

On a trusted Wi-Fi network, enable Developer options by tapping **Build number**
seven times in **About phone**. In **System → Developer options**, turn on USB
debugging and Wireless debugging. Open Shizuku, allow its pairing notification
and tap **Pairing**. In Android's **Wireless debugging** page choose **Pair
device with pairing code**. Enter the code in Shizuku's notification on the
phone. Return to Shizuku and tap **Start**. Pairing alone does not start the
service.
[Shizuku setup and troubleshooting](https://shizuku.rikka.app/guide/setup/)

**After reboot**, unlock Android once, start Shizuku again and check Freefall's
Setup section. Pair again only if Android forgot the pairing. Keep debugging
access limited to trusted hosts. Revoke unused pairings when finished.

## Choose what to allow

Open **Settings → Voice assistant**. The choices below are independent.

- **Allow use while locked** — Off by default, including when upgrading from a
  build without this choice. Only enable it if anyone who invokes Freefall may
  use your signed-in apps and hear replies without unlocking. This applies to
  all virtual display sessions. Android may light the lock screen.
- **Notification access** — Optional Android permission to read and interact
  with the phone's notifications. Opening the virtual notification list exposes
  its contents to Skydive. Freefall blocks actions marked as requiring
  authentication while locked. Permission to **post** Freefall's own session
  notification is separate.
- **Share notification summaries** — Off by default. With notification access,
  turning this on sends up to ten recent notifications at the start of each
  virtual session. Leave it off unless the owner requests automatic sharing.
- **Unrestricted battery** — Optional. Use **Allow** to exempt Freefall from
  battery optimization if sleep delays connections. This can use more battery.
  It cannot guarantee network or VPN readiness.
- **Assistant gesture interrupts** — On by default. Repeat the gesture while
  Freefall is thinking, acting or speaking, or tap **Interrupt**. It stops
  speech and queued work, keeps mute, and starts a fresh conversation on the
  same display. A command already sent to Android may finish. When **New
  conversation** appears, unmute if needed and repeat any instructions you
  still want Skydive to follow.

For a locked test, end the unlocked session, lock the phone and let the display
go dark. Use the configured gesture, wait for **Listening**, then say “Open
Calculator and tell me which buttons you see.” Ask Freefall to go Home.
Check that it returns to Apps. Tap **End** and confirm the mic indicator goes
away. **Hide** leaves the session running. Verify the keyguard stayed locked.
Some apps require authentication or refuse to open on another display.
Android must deliver the gesture. There is no always-listening wake word.
A screen-off test does not establish overnight reliability. On a foldable, check
the cover and inner screens separately.

To reverse setup, end any session, switch off locked use and summaries, and
restore the previous Android assistant and power gesture. Revoke optional
permissions or battery exemptions you no longer want in Android Settings.

## ADB runbook

These examples use Bash on a trusted computer. Use Android
[SDK Platform Tools](https://developer.android.com/tools/adb) and Build Tools,
or enter `nix develop .#android` from this checkout. Use the owner's chosen
phone and profile. Do not infer consent to locked use, notification access,
summaries, or changing the default assistant from an install request. Let the
owner complete unlock, pairing and sign-in prompts. Never record codes, tokens,
raw logs, screenshots or notification text in a handoff.

### Identify the device

Prefer USB for large APKs. Enable USB debugging and approve the computer on the
unlocked phone. For wireless debugging, use `adb pair HOST:PAIR_PORT` at the
interactive prompt, then `adb connect HOST:CONNECT_PORT` with the address from
the main Wireless debugging page. The pairing and connection ports differ and
can change.

```bash
adb devices -l
# Set DEVICE to the intended phone's first column, including any port.
: "${DEVICE:?Choose a device from adb devices -l}"
freefall_adb() {
  adb -s "$DEVICE" "$@"
}
pkg=io.github.colonelpanic8.freefall
freefall_adb get-state
freefall_adb shell getprop ro.product.model
freefall_adb shell getprop ro.serialno
freefall_adb shell getprop ro.build.version.sdk
freefall_adb shell am get-current-user
freefall_adb shell dumpsys package "$pkg" | grep -E 'version(Code|Name)='
```

Check the model and hardware serial against the intended phone before any write
and after reconnecting. USB and wireless entries can refer to the same hardware.
The examples assume the owner's primary profile. End any active session and
record the installed version, current assistant and settings before changing
them.

### Verify and update the release

Use GitHub CLI and `sha256sum`. Set `ANDROID_HOME` to the SDK path and adjust
the Build Tools version below if necessary. Pin the chosen release, including
the leading `v`. Use a fresh directory and stop on any failed check. The signing
certificate below was verified on the official 0.12.3 and 0.12.4 APKs.
Investigate a mismatch before upgrading.

```bash
tag=v0.12.6  # Set to the release being deployed.
out=$(mktemp -d)
(
  set -euo pipefail
  gh release download "$tag" --repo colonelpanic8/freefall --dir "$out" \
    --pattern freefall.apk --pattern SHA256SUMS
  cd "$out"
  grep ' freefall.apk$' SHA256SUMS | sha256sum -c -
  sdk="$ANDROID_HOME/build-tools/37.0.0"
  cert=d14f3a7305168a939fd0a110cbb334fe56953cfb188920738f60f01ea73866ec
  "$sdk/apksigner" verify --print-certs freefall.apk |
    grep -F "certificate SHA-256 digest: $cert"
  "$sdk/aapt" dump badging freefall.apk | grep '^package:'
)
```

Match the package, version name and version code to the release. In this
checkout `scripts/android/version-code.sh "$tag"` gives the expected code. Once
the checks pass, use `freefall_adb install -r "$out/freefall.apk"`. Stop on a
signature or downgrade error and identify the installed variant. Uninstalling or
clearing data loses the login and the user's settings.

If a connection drops, check whether the install process or a package installer
session is still running and read back the installed version before trying
again. Reconnect over USB if necessary. Compare the installed digest to the
downloaded one where Android allows reading the APK.

```bash
freefall_adb shell dumpsys package "$pkg" | grep -E 'version(Code|Name)='
base=$(freefall_adb shell pm path "$pkg" |
  sed -n 's/^package:\(.*\/base\.apk\).*/\1/p')
test -n "$base" && freefall_adb shell sha256sum "$base"
sha256sum "$out/freefall.apk"
```

### Start Shizuku over ADB

Open Shizuku once. Prefer its displayed start command for the installed version,
using `freefall_adb shell` in place of an unqualified `adb shell`. If the legacy
`start.sh` file is missing, this
[Shizuku launcher](https://github.com/RikkaApps/Shizuku/releases) works on the
tested arm64 Pixels. Run it only when the server is stopped.

```bash
freefall_adb shell '
  if ! pidof shizuku_server >/dev/null; then
    apk=$(pm path moe.shizuku.privileged.api | sed -n "1s/^package://p")
    test -n "$apk" && test -x "${apk%/*}/lib/arm64/libshizuku.so" || exit 1
    "${apk%/*}/lib/arm64/libshizuku.so"
  fi
'
freefall_adb shell pidof shizuku_server
```

Open Freefall with `freefall_adb shell am start -W -n "$pkg/.MainActivity"`.
Follow [First working session](#first-working-session) in the UI. Check each
switch's current value before tapping, then read it back. An Android permission
alone does not prove a live connection to Shizuku.

### Verify and troubleshoot

```bash
freefall_adb shell cmd role get-role-holders android.app.role.ASSISTANT
action=android.intent.action.VOICE_COMMAND
freefall_adb shell cmd package query-activities --brief -a "$action"
freefall_adb shell cmd package resolve-activity --brief -a "$action"
freefall_adb shell settings get secure voice_interaction_service
freefall_adb shell dumpsys voiceinteraction |
  grep -E 'mComponent=|mBound=true mService=|mShown='
freefall_adb shell dumpsys package "$pkg" |
  grep -E 'RECORD_AUDIO:|BLUETOOTH_CONNECT:|shizuku.manager.*granted='
freefall_adb shell dumpsys window policy |
  grep -E 'mLongPressOnPowerBehavior=|showing='
freefall_adb shell dumpsys power | grep '^  mWakefulness='
freefall_adb shell dumpsys deviceidle | grep -E '^  mState=|^  mForceIdle='
freefall_adb shell dumpsys deviceidle whitelist | grep -F ",$pkg,"
```

The role should name the release package and the service should end in
`.assistant.FreefallVoiceInteractionService`. For Bluetooth, the query should
list Freefall's `.assistant.HeadsetAssistantActivity`. If resolution returns
`ResolverActivity`, use the [headphone button](#use-the-headphone-button) to
choose the app. Querying is safe while idle. Starting the intent or saving
**Always** can turn on the mic. Allow a few seconds to rebind
after installation. An empty battery match is normal without the optional
exemption. For a live test, agree on a time to use the mic, note the start time
and use the real gesture. On a Pixel configured with
`mLongPressOnPowerBehavior=LONG_PRESS_POWER_ASSISTANT`, an authorized tester can
use `freefall_adb shell input -d 0 keyevent --longpress KEYCODE_POWER` once.
Check the card before repeating the gesture because it can interrupt an active
turn. Inspect just the new status events.

The same events are in the app under **Settings → Log**, where they can be copied
or shared without ADB.

```bash
freefall_adb logcat -d -v time -s FreefallController:I FreefallNetwork:I \
  FreefallPeer:I FreefallSession:I FreefallVirtualDisplay:I FreefallHeadset:I |
  grep -E -e 'Session [0-9]+|resized|validated=|display ready|ICE |session.created' \
    -e 'FreefallHeadset' |
  tail -30
freefall_adb shell dumpsys activity services "$pkg/.service.FreefallService" |
  grep -o 'isForeground=[a-z]*'
freefall_adb shell dumpsys display | grep -c freefall-virtual || true
```

During the locked Calculator test, run these checks before and after opening
the app. On the Fold, the phone display is 0. The Apps grid and Calculator
should share a different display number. Android's overall wake state can
change to Awake while the physical panel stays off.

```bash
freefall_adb shell dumpsys window policy | grep ' showing='
freefall_adb shell dumpsys display |
  grep 'mBaseDisplayInfo=DisplayInfo.*displayId 0,' |
  grep -oE 'state [A-Z_]+, committedState [A-Z_]+'
freefall_adb shell dumpsys activity activities |
  awk '/^Display #[0-9]/ {id=$2}
       /ActivityRecord.*VirtualAppsActivity/ {print id, "Apps"}
       /ActivityRecord.*com.google.android.calculator\// {print id, "Calculator"}
      ' | sort -u
```

- **No card** — Verify the default app and gesture separately. Test from the
  main screen, then with the gesture. Android must deliver the invocation.
- **Skydive says it cannot act** — Open Freefall and read the action list. Each
  skipped action gives its reason. The `Session … finished` log line counts them
  as `refused={code=count}`. The log command above prints no typed text, screen
  contents or credentials, so its output can go in a bug report.
  `screen_control_paused` means Freefall is still open: switch to the app you
  want controlled. For `screen_changed_look_again`, ask Skydive to look again.
- **Screen control fails** — Confirm Shizuku is running and Freefall is
  authorized. A ROM may still reject the secondary display or input.
- **Shizuku did not start Freefall's helper in time** — On some MediaTek
  devices, Shizuku runs and Freefall is authorized, but Android crashes the
  helper process before Freefall's code loads. See
  [Shizuku issue 1198](https://github.com/RikkaApps/Shizuku/issues/1198).
  If restarting Shizuku does not help, check for an update. An
  [upstream change](https://github.com/RikkaApps/Shizuku-API/commit/707ea66b11a1a974b975a3b4af4e9fe57c0f11cd)
  removes the call that crashes, but it is newer than Shizuku 13.6.0 and
  Freefall cannot apply it for you. Until your Shizuku includes it, set up
  Portal and choose **Settings → Screen control → Portal first**. Turn
  **Virtual display** off and use **Share screen**. Keep Shizuku running: Freefall
  uses it to confirm that Portal is the app receiving your Portal token, which
  works even when the helper crashes. Portal only works for that
  regular screen share. Voice assistant, virtual display and locked use still
  need Shizuku's helper.
- **Couldn't type** — Freefall found no text field it could safely type into, so
  it typed nothing and kept the session running. Tap the field, then ask again.
  The message names the reason, which helps when reporting a problem.
- **Another app is using Portal's port** — Freefall found a different app
  listening where Portal should be and did not send it your Portal token. Check
  that Portal's local server is on, or choose another port in both apps. Only
  official Mobilerun Portal releases signed by Droidrun are accepted.
- **Only wallpaper appears** — Confirm version 0.12.6 or later. Use **Home** in
  the preview or ask the assistant to open Apps. During an authorized test,
  check that `VirtualAppsActivity` and then Calculator appear on the same
  secondary display as Freefall. A connected microphone alone proves nothing
  about app control. Check `showing=true` in window policy throughout the test.
- **Headphone button opens Freefall but it hears the phone mic** — Check the
  optional Bluetooth permission. Use the actual button for testing. A simulated
  voice command lacks the originating headset information. Verify the active
  recording input in Android's audio policy for Freefall's UID. A route request
  in the log alone cannot confirm which microphone supplied audio.
- **Connecting times out** — Check actual HTTPS connectivity to ChatGPT on the
  phone. Android can report a validated VPN even with substantial packet loss.
  Check Wi-Fi and VPN health before changing credentials. Ask before testing on
  cellular and restore the original network afterward.
- **No sound** — Check media volume, audio route and Android's text-to-speech
  sample. A successful start should show **Listening**, `session.created` and
  `First microphone buffer received`. Verify the spoken reply separately.
- **After End** — Confirm the foreground session and virtual display disappear.
  The Android assistant service may stay bound. Restore any temporary test
  settings. Record version, lock state, network type, time to first audio and
  what remains untested. Distinguish a dark screen from
  [Android deep idle](https://developer.android.com/training/monitoring-device-state/doze-standby)
  and forced idle from a naturally idle phone.
