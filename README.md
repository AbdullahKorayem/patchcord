<p align="center"><img src="assets/icon.png" width="96" alt=""></p>
<h1 align="center">Patchcord</h1>
<p align="center">Send files between two computers over an Ethernet cable.<br>No IP addresses, shared folders or terminal.</p>

<p align="center">
  <img src="docs/copying.png" width="380" alt="Copying a folder, with progress for each file">
  <img src="docs/accept.png" width="380" alt="The other computer asks before it accepts">
</p>

Plug a cable between two computers, open Patchcord on both, and drop files or folders on the window. It also works when both are on the same Wi-Fi or router.

- Works between Windows, macOS and Linux in any combination
- Shows progress for every file, with speed and time left
- Continues where it stopped if the cable comes out
- Checks every file after copying
- Encrypts the connection, and asks before accepting files from a new computer
- Never replaces a different file with the same name

## Install

Download the file for your computer from [**Releases**](https://github.com/AbdullahKorayem/patchcord/releases/latest). Use the same version on both computers.

| Your computer | File |
| --- | --- |
| Windows 10 or 11 | `Patchcord-windows-x64.exe` |
| Mac, Apple chip or Intel, macOS 11 or later | `Patchcord-macos.zip` |
| Linux, Intel or AMD | `Patchcord-linux-x64.tar.gz` |
| Linux, ARM | `Patchcord-linux-arm64.tar.gz` |

The apps aren't signed with a paid certificate, so Windows and macOS warn you the first time.

**Windows:** if you see "Windows protected your PC", click **More info**, then **Run anyway**. Patchcord then asks to be allowed in Windows Firewall. Do this on both computers.

**macOS:** unzip it and open Patchcord. When macOS stops it, go to **System Settings → Privacy & Security** and click **Open Anyway**. Allow access to the local network when asked.

**Linux:** unpack it and run `Patchcord`. If you use a firewall, open port 47810 for TCP and UDP, for example `sudo ufw allow 47810`.

## Use

1. Connect the computers with an Ethernet cable. Any normal cable works.
2. Open Patchcord on both. They find each other in a few seconds.
3. Drop files or folders on the window, or click **Choose Folder**.
4. On the other computer, check that both show the same number and click **Accept**.

Files are saved in `Downloads/Patchcord` unless you choose another folder.

If something goes wrong, the log is in `%APPDATA%\Patchcord\log.txt` on Windows and `~/.config/Patchcord/log.txt` on macOS and Linux. Don't share `config.json` from the same folder: it holds this computer's private key.

## What has been tested

Large copies were tested between two Linux systems, and between Linux and the Windows version running in Wine. An earlier version was used between two real Windows PCs. The automatic builds start the app on Windows, macOS and Linux, but a full copy to or from a real Mac hasn't been tested yet. If you try it, please [open an issue](https://github.com/AbdullahKorayem/patchcord/issues) and say how it went.

## Build it yourself

Install [Rust](https://rustup.rs), then:

```sh
cargo build --release
```

The app is in `target/release`. On Ubuntu or Debian, first run `sudo apt install libfontconfig1-dev libxkbcommon-dev`.

## How it works

Each computer announces itself on UDP port 47810, using IPv6 link-local addresses that need no setup, and IPv4 as well. Files go over TCP on the same port, encrypted with the Noise protocol (XX pattern, X25519, ChaCha20-Poly1305) and checked with BLAKE3. The 6-digit number comes from both computers' keys, so it only matches when nobody is in between.

## Licence

[MIT](LICENSE). Other parts are listed in [THIRD-PARTY.md](THIRD-PARTY.md).

<a href="https://slint.dev"><img alt="Made with Slint" src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" height="56"></a>
