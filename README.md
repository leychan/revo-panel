# RevoPanel

[简体中文](README.zh-CN.md)

RevoPanel is a Linux desktop control panel for MECHREVO laptops. It was first tested on the Yaoshi `X6AR55xY` with Manjaro and KDE Plasma.

## Screenshots

![Hardware overview with CPU temperatures, battery status, and coolant flow](docs/screenshots/overview.png)

| Keyboard lighting | Chassis lighting |
| --- | --- |
| ![Keyboard effects, backlight brightness, and color controls](docs/screenshots/keyboard-lighting.png) | ![Chassis light bar controls and lid logo availability](docs/screenshots/chassis-lighting.png) |

| External liquid cooler | System settings |
| --- | --- |
| ![Coolant flow, pump, fan, and lighting controls](docs/screenshots/liquid-cooler.png) | ![Language, appearance, power, and display settings](docs/screenshots/system-settings.png) |

## Install

- **Arch Linux / Manjaro** Install [`revo-panel-bin`](https://aur.archlinux.org/packages/revo-panel-bin) from the AUR, or install the downloaded `.pkg.tar.zst` with `sudo pacman -U ./package.pkg.tar.zst`, using its actual filename.
- **Ubuntu 24.04 and compatible distributions** Install the downloaded `.deb` with `sudo apt install ./package.deb`, using its actual filename.
- **Other x86_64 Linux distributions** Download the AppImage, make it executable, and run it.

All installers are available on the [GitHub Releases page](https://github.com/leychan/revo-panel/releases).

## Features

- **Monitoring** CPU temperature and load, battery health and discharge power, USB-C power negotiation, and NVIDIA GPU sleep status. Detailed NVIDIA metrics are read on demand.
- **Lighting** Keyboard brightness, colors and effects, plus supported chassis lighting zones.
- **External cooling** Automatic discovery and reconnection, flow monitoring, pump and fan controls, and lighting for compatible BlueZ coolers such as the LCT22002.
- **System settings** Linux power profiles, KDE display brightness and refresh rate, touchpad control, and an Intel turbo limit while on battery. The power, display, GPU, and touchpad cards can be rearranged.
- **Desktop** System tray, light and dark themes, and English or Simplified Chinese. The language follows the system on first launch and can be changed under **System settings → Appearance → Language**.

## Compatibility

Keyboard and chassis lighting were tested with ITE devices `048d:600b` and `048d:7001`. The front light bar is supported on the tested machine. Availability of the lid logo, internal fan controls, and battery charge limits depends on the model and the interfaces exposed by its Linux drivers.

KDE-specific controls use KScreen and KWin. Bluetooth cooling uses BlueZ. RevoPanel remembers the battery turbo preference. Lighting and turbo control share one authorization per app session when required.

## Build from source

Install the [Tauri Linux prerequisites](https://v2.tauri.app/start/prerequisites/#linux), Rust, Node.js, and pnpm.

```sh
pnpm install --frozen-lockfile
pnpm tauri dev
```

Use `pnpm dev` for a browser preview with sample data. Use `revo-panel --help` to see the desktop binary's diagnostics.

Use `revo-panel --background` (or `--autostart`) for tray-first login startup. Existing KDE `app-RevoPanel@autostart.service` launches are also recognized. The UI is created on demand; if no tray host is available, a window opens automatically. Hidden and minimized windows stop display sampling and release their WebView after 30 seconds. Hardware discovery, cooler reconnection, receipts, and enabled turbo policies stay in Rust; reopening refreshes immediately without restarting helpers or resending settings.

On the first UI opening after upgrade, legacy hardware preferences migrate from localStorage to `hardware-preferences-v1.json` in the application configuration directory. Until that migration, a first tray-only startup does not assume preferences or restore lighting/turbo controls. Chassis settings are displayed from the last confirmed command and never replayed when rebuilding a window. Existing language, appearance, and legacy storage remain available. Only a real quit drains operations and stops helpers, restoring turbo settings.

Run `pnpm test` and `cargo test --manifest-path src-tauri/Cargo.toml --locked` for lifecycle unit tests. For an isolated GUI check, run `pnpm build`, build with `cargo build --manifest-path src-tauri/Cargo.toml --features custom-protocol,session-test --locked`, then run `python3 tests/lifecycle.py src-tauri/target/debug/revo-panel`. This uses an isolated D-Bus session and temporary configuration on the current X11/XWayland display, measures process-tree PSS/SwapPss, and operates only its own windows. The opt-in test binary disables real hardware, system settings, and pkexec; never use it for daily operation or packaging. Real Bluetooth, authorization cancellation, and long-running behavior need separate validation.

## Releases and AUR

The [Linux packaging workflow](.github/workflows/package-linux.yml) builds x86_64 AppImage, Debian, and Arch packages. A version tag such as `v0.1.2` publishes them to GitHub Releases. Stable releases can also update the AUR package when the repository has the `AUR_SSH_PRIVATE_KEY` secret and the associated AUR account is verified. To retry an AUR publication, run the workflow on the default branch with `aur_release_tag` set to an existing release tag.

## License and credits

[GPL-3.0-only](LICENSE). Hardware protocol references include [OpenRevo](https://github.com/faintonce/open-revo), [iteglow](https://github.com/JeanElsner/iteglow), and [TUXEDO Control Center](https://github.com/tuxedocomputers/tuxedo-control-center).
