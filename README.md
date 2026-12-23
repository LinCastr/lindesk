<p align="center"><img src="crates/app/assets/icon.png" width="96" alt=""></p>
<h1 align="center">lindesk</h1>
<p align="center">Low-latency remote desktop for Linux, with native Wayland support.</p>

![The Share this PC page, showing the 10-digit ID to give to the other person](docs/images/share.png)

lindesk lets you see and control another Linux computer, in the style of AnyDesk or Parsec. You exchange a 10-digit ID, the other person accepts, and you are in. There are no accounts and no central server: the two computers talk directly, encrypted.

It works between computers on the **same local network or the same VPN**. Over the open internet you need to forward a port; see [Connecting over the internet](#connecting-over-the-internet).

- [Install](#install)
- [Share your screen](#share-your-screen)
- [Connect to another computer](#connect-to-another-computer)
- [Troubleshooting](#troubleshooting)
- [Security](#security)
- [Command line](#command-line)
- [Development](#development)

## Features

- **Fast video:** H.264 encoded on the GPU (VA-API or NVENC, with x264 as fallback), up to 60 fps. Late frames are dropped, not queued.
- **Remote mouse and keyboard**, on any compositor.
- **Separate remote cursor:** the person connecting gets a blue cursor on the shared screen. The local pointer stays free until they click, drag or scroll.
- **Clipboard sync** for text, **chat**, **file transfer** (up to 100 MiB per file), **system audio** and **session recording**.
- **Unattended access** with an optional password.
- **Automatic updates**, with the signature checked before installing.
- Interface in English and Portuguese.

## Install

Requires Linux on x86_64.

```bash
curl -fsSL https://raw.githubusercontent.com/LinCastr/lindesk/main/install.sh | bash
```

This installs to `~/.local/bin`, without root, and adds lindesk to your app menu. Install it on both computers.

lindesk uses your system's libraries, and the app tells you if a required one is missing:

| Distro | Packages |
|---|---|
| Arch | `sudo pacman -S --needed pipewire gst-plugin-pipewire gst-plugins-base gst-plugins-bad gst-plugin-va gst-libav` |
| Debian, Ubuntu | `sudo apt install pipewire gstreamer1.0-pipewire gstreamer1.0-plugins-base gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-vaapi` |
| Fedora | `sudo dnf install pipewire pipewire-gstreamer gstreamer1-plugins-base gstreamer1-plugins-bad-free gstreamer1-vaapi` |

The computer that **shares its screen** also needs:

- An xdg-desktop-portal backend with screen capture: `xdg-desktop-portal-hyprland`, `-kde`, `-gnome` or `-wlr`.
- Access to `/dev/uinput`, so the other person can use the mouse and keyboard. On most distros, run this and log in again:

  ```bash
  sudo usermod -aG input $USER
  ```

  This lets every program you run read your input devices. Skip it if you only want to share a view of the screen.

To uninstall:

```bash
curl -fsSL https://raw.githubusercontent.com/LinCastr/lindesk/main/install.sh | bash -s -- --uninstall
```

## Share your screen

1. Open lindesk. On **Share this PC**, click **Start sharing**.
2. The first time, your system asks what to share. Choose the **whole screen**: if you share a single window, remote clicks land in the wrong place.
3. Give the 10-digit **ID** to the other person.
4. When they connect, choose **Accept** (this time only), **Always allow** (never ask again for that computer) or **Reject**.

If you move your own mouse, remote mouse control pauses for 3 seconds, so you can always take over.

The ID comes from your network address, so it changes when you switch networks. lindesk prefers a VPN if you have one. To pick another, click **Use another network…**.

**Unattended access:** set a password in **Settings → Unattended access password**. Anyone with the ID and that password gets in without your approval, so use a strong one. lindesk still has to be open and sharing.

## Connect to another computer

![The Connect page, with fields for the ID and the optional password](docs/images/connect.png)

1. Open lindesk and go to **Connect**.
2. Type the other computer's ID, and the password if it has one.
3. Click **Connect** and wait for the other person to accept.

Computers you have used appear under **Saved & recent computers**.

Shortcuts in the remote screen window:

| Shortcut | Action |
|---|---|
| `F11` | Full screen |
| `Ctrl+Shift+I` | Pause or resume sending mouse and keyboard |
| `Ctrl+Shift+1` | Original size or fit to window |
| `Ctrl+Shift+M` | Mute audio |
| `Ctrl+Shift+R` | Start or stop recording |
| `Ctrl+Shift+Delete` | Send `Ctrl+Alt+Delete` |

Received files go to `~/Downloads/lindesk` and recordings to `~/Videos/lindesk`. If those parent folders do not exist, lindesk uses `~/lindesk-files` and `~/lindesk-recordings`.

## Connecting over the internet

The easiest way is to put both computers on the same VPN, such as Tailscale, Netbird, WireGuard or Radmin. lindesk detects it and builds the ID from the VPN address.

Without a VPN, forward **UDP port 7000** on the router of the computer that shares its screen. Then click **Use another network… → Detect public address** to get the right ID. This asks a public STUN server run by Google for your address.

## Troubleshooting

| Problem | What to do |
|---|---|
| No answer from the other computer | Check that it is sharing, that both are on the same network or VPN, and that its firewall allows UDP port 7000. With ufw: `sudo ufw allow 7000/udp`. |
| You see the screen but cannot control it | On the shared computer, turn on **Settings → Allow control** and check access to `/dev/uinput` (see [Install](#install)). |
| Clicks land in the wrong place | Share the whole screen, not a window. With several monitors, clicks may be off; this is not supported yet. |
| The wrong screen is shared | Use **Settings → Remembered screen → Forget**, then share again. |
| Menus do not open on hover | Expected: the real pointer only moves on click, drag or scroll. |
| No blue cursor on the shared computer | GNOME does not support the overlay it uses. |
| `Super` and some shortcuts act on your own computer | Your compositor catches them before lindesk does. |
| Choppy video | Choose **Low bandwidth** under **Settings → Quality** on the shared computer. |
| No sound | Install `gst-plugins-base` (it provides Opus) on both computers. |

Logs are in `~/.config/lindesk/logs/`: `host.log` for sharing and `view.log` for connecting.

## Security

- **Access:** nobody gets in without your approval, unless you marked their computer **Always allow** or set an unattended password. You can remove trusted computers in Settings.
- **Encryption:** all traffic uses the Noise XX protocol with ChaCha20-Poly1305. Each computer has its own X25519 key.
- **Verification:** both sides show the same 4-digit code. Compare it by voice the first time you connect. After that, lindesk remembers the other computer's key and refuses to connect if it changes.
- **The ID is not a secret.** It is your IPv4 address written as one number, so anyone who sees it can work out that address.

## Command line

```bash
lindesk host --listen 0.0.0.0:7000   # share; answer y (once), a (always) or n in the terminal
lindesk view 3232235826              # connect to an ID; add :port if it is not 7000
```

Run `lindesk host --help` or `lindesk view --help` for all options.

## Development

You need Rust and the GStreamer development files. On Debian or Ubuntu:

```bash
sudo apt install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
cargo build --release -p lindesk-app   # target/release/lindesk
cargo test --workspace
```

| Crate | Contents |
|---|---|
| `crates/app` | Desktop window, command line and updater |
| `crates/host` | Screen capture, encoding and input control |
| `crates/client` | Decoding and the remote screen window |
| `crates/proto` | Wire format, encryption and loss recovery |

**Releasing:** push a tag `vX.Y.Z` that matches the version in `Cargo.toml`. GitHub Actions builds, signs and publishes it.

Planned: connecting over the internet without port forwarding, multiple monitors and GPU rendering in the viewer.

## License

[MIT](LICENSE)
