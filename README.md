# DualSense Hub

A small native Windows app that makes a PS5 controller's features work on your PC: adaptive
triggers, haptics, lights, speaker, microphone, motion sensors and more. Written in Rust.

![The app showing a live drawing of the controller](assets/screenshot.png)

## Download

Get **DualSenseHub-Setup.exe** from the [latest release](https://github.com/oelctric/dualsense-hub/releases/latest)
and run it. It installs for your Windows account only, with no administrator password.

The program is not code-signed, so Windows may say **"Windows protected your PC"**. Choose
**More info**, then **Run anyway**, or build it yourself from this source.

<img src="assets/installer.png" alt="The installer" width="300">

Xbox mode and hiding the controller also need two free drivers:
[ViGEmBus](https://github.com/nefarius/ViGEmBus/releases/latest) and
[HidHide](https://github.com/nefarius/HidHide/releases/latest). Everything else works without them.

To remove it, use **Settings > Apps** in Windows.

## Updates

The app asks GitHub for the newest release a few seconds after starting, then every four hours.
When there is one, you get a notice by the clock and an **Update** button. Press it and the app
downloads the installer, checks it against the release's SHA-256 checksum, swaps itself and
reopens. Your settings are kept. Nothing about you is sent, and you can switch the checking off on
the **Games** page.

## Speaker and mic over Bluetooth

Turn on **Speaker and mic for every program** on the **Sound** page and Windows sees your wireless
controller as if it were plugged in with a cable. Any program can then pick it as speaker and
microphone, and games with PS5 support get a "wired" controller to talk to.

It needs the free [usbip-win2](https://github.com/vadimgrn/usbip-win2/releases/tag/v.0.9.8.1) driver
(tried with 0.9.8.1). The app plays a pretend USB controller over it, on this PC only (127.0.0.1).

- Off by default. It stands in for one wireless controller.
- Your default speaker and microphone stay as they were. Pick the controller inside the program
  that should use it.
- With [HidHide](https://github.com/nefarius/HidHide) installed, games see only the pretend
  controller, not both.
- Delay from a program to vibration through the pretend speaker: about 115 ms on one PC with
  **Lowest delay** on (measured with the motion sensor). That is slower than the app's own sound
  haptics.
- Checked so far: inputs, vibration sent through the new speaker (with the motion sensor), and the
  speaker and microphone by ear. Triggers inside a real game have **not** been checked.

## Headphones in the controller

Plug headphones into the controller and the PC's sound moves to them, as on a PS5. Unplug them, or
disconnect the controller, and it moves back to your speakers. Over Bluetooth this needs **Speaker
and mic for every program** switched on. Programs you have pointed at a particular speaker stay
there. Switch it off with **Headphones replace the TV** on the **Sound** page.

## TV and controller speaker together

The controller's speaker plays along with your normal speakers, over Bluetooth. By default it plays
**Game only**: chat, music and browser sound stay on your speakers, and with no game running the
controller is quiet. Choose **Everything** to copy the whole PC. Needs Windows 10 version 2004 or
newer.

A program counts as a game if it is in a game library folder (Steam, Epic, GOG and others) or if
Windows' own Game Bar knows it. If yours is not found, the **Sound** page lists the programs that are
playing sound: click your game once and it is remembered by its file name. With several open, it is the one you last had in front. While a game
plays this way, **Feel any game or music** also follows only that game.

## Using it

Closing the window keeps it running as an icon by the clock, so your trigger and light settings
stay on. To stop it, press **Quit**, or right-click the icon. Keys 1 to 6 switch pages.

| Your game | What to do |
|---|---|
| Has its own PS5 support | Use the USB cable. In Steam, turn *Steam Input* off for it. The app goes hands off by itself; if it misses the game, turn on **Hands off now**. |
| Only knows Xbox controllers | Turn on **Pretend to be an Xbox controller**. If buttons act twice, also turn on **Hide the PlayStation controller**. |
| Has a DSX trigger mod | Leave **Let game mods made for DSX control the triggers** on. Close DSX itself first. |
| Has no PS5 support | Pick a trigger preset. The feel is fixed, since the app can't know what is happening in the game. |

### Hands off by itself

While a game with its own PS5 support is running, the app leaves the triggers, lights and vibration to
the game. Your **Volume**, **Mic volume**, **Game vibration** and trigger **Force** still count, and
**TV and controller speaker together** keeps playing. With **Speaker and mic for every program** on,
your settings are applied to everything the game sends. Without it, a game can set its own volume
after you, and its vibration can only be turned down. The app recognises such a game by Sony's controller library (`libScePad.dll`) or
its trigger command names inside the game's program, and only reads files on disk to do it. It
cannot spot every game.

### More than one controller

Up to four work at once, each with its own player color and dots, and its own Xbox controller in
Xbox mode. This has automatic tests but **has not been tried with two real controllers**.

### Game mods

Mods that talk to DSX work with this app instead. With a gun click on a trigger, the Xbox
controller the game sees stays unpressed until the click gives way, so a shot does not come
before you feel it.

## Features

Tested on one standard DualSense.

| Feature | Notes |
|---|---|
| Adaptive triggers | Stiff wall, ramp, gun click, buzz, bow, galloping, machine |
| Rumble and HD haptics | Including turning the PC's sound into vibration |
| Speaker, microphone, headphone jack | |
| Light bar, player dots, mute light | |
| Buttons, sticks, touchpad, motion sensors, battery and charging | |
| Touchpad or tilt as a mouse | |
| Xbox controller mode with rumble | Needs ViGEmBus |
| USB cable and Bluetooth | See the limits below |

## Limits

- Using the speaker or microphone over Bluetooth needs the extra driver above. Sound shares the
  radio with the buttons, so a weak Bluetooth link drops more easily.
- A controller that is plugged in **and** still connected over Bluetooth plays sound only over
  Bluetooth. Hold the PS button for 10 seconds to disconnect it first.
- No firmware updates and no factory, pairing or calibration commands: a mistake could
  permanently damage the controller.
- Games cannot be given adaptive triggers they never send.

## If Bluetooth keeps dropping

Check the PC's Bluetooth antennas, use the cable, or turn off **Feel any game or music**. Windows
records each drop in its System log under `HidBth`.

## Audio delay

Game sound to vibration, measured with the controller's own motion sensor on one PC: about 84 ms
over USB and 72 to 86 ms over Bluetooth with **Lowest delay** on. About 56 ms of that is inside the
controller. **Lowest delay** takes the controller's speaker for this app alone; turn it off if
something else needs it or the sound crackles.

Over Bluetooth, sound breaks up easily with **Lowest delay** on. With it off, the controller's speaker
runs about 125 ms behind and rides out a busy radio, except while the controller also vibrates.

## Build it yourself

Needs [Rust](https://rustup.rs).

```powershell
cargo build --release
```

The program is `target\release\DualSenseHub.exe`. Run it under a name containing "Setup" and it
is the installer. `cargo test --release` runs the tests that need no controller;
`DualSenseHub.exe selftest` checks a connected controller with its own sensors.

To publish a new version, raise `version` in `Cargo.toml`, commit, and run `.\release.ps1`.

## Files

- `src/protocol.rs`: the controller's byte format and trigger effects (notes in `PROTOCOL.md`)
- `src/device.rs`: USB and Bluetooth link
- `src/engine.rs`: player numbers, and one loop per controller
- `src/audio.rs`, `src/bt_audio.rs`: sound and vibration, over cable and Bluetooth
- `src/system.rs`: mouse, Xbox controller, HidHide, autostart
- `src/dsx.rs`: trigger mod support
- `src/usb.rs`, `src/bridge.rs`: the pretend wired controller. Its USB descriptors match the dumps in
  [dualsense-bluetooth-as-usb](https://github.com/arpan2711/dualsense-bluetooth-as-usb) (MIT)
- `src/games.rs`: notices a running game with its own PS5 support
- `src/update.rs`, `src/setup.rs`: updates, and the installer
- `src/window.rs`, `src/gfx.rs`, `src/widgets.rs`, `src/pages.rs`: the window, drawn with Direct2D
- `src/pad.rs`: turns `assets/controller.jpg` into the live controller picture
- `vendor/hidapi`: [hidapi-rs](https://github.com/ruabmbua/hidapi-rs) (MIT) with a one-line change,
  so a slow gadget elsewhere on the PC does not hold up the controller

## Not affiliated with Sony

This is an independent project, not made or endorsed by Sony Interactive Entertainment.
PlayStation, DualSense and PS5 are their trademarks.
