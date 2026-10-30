## Launcher (BETA)

Launcher will allow you to manage old, current and new installations of BALVR streamer and allow to automatically install and upgrade to specific BALVR app version on headset

### Installation

* Download `balvr_launcher_windows.zip` (on Windows) or `balvr_launcher_linux.tar.gz` (on Linux) from the release [download page](https://github.com/AkaiMage/BALVR/releases/latest) and extract into a path that contains only ASCII characters (english only) and has edit permissions without administrator or root rights.
* Run `BALVR Launcher.exe` (on Windows) or `balvr_launcher_linux/BALVR Launcher` (on Linux)
* Press `Add version` button
* For default installation keep channel and version as is and press `Install`
* Wait until it finishes downloading, installing (depends on your connection)
* To install BALVR app on headset, use button `Install APK`
* In the list, to open streamer app (PC) press `Launch`. You will be greeted with a setup wizard. Follow the setup to set the firewall rules and other settings.

### Usage

* Before launching SteamVR through BALVR, please install it. First time launch will result in steamvr being blank and BALVR will not work - close it and start again. It will have registered driver and should work.
* Launch BALVR app on your headset. While the headset screen is on, click `Trust` next to the device entry (in the BALVR streamer app on PC, in the `Devices` tab) to start streaming.
* You can change settings on the PC in the `Settings` tab. Most of the settings require to restart SteamVR to be applied. Use the apposite button on the bottom right corner.

For any problem visit the [Troubleshooting page](https://github.com/alvr-org/ALVR/wiki/Troubleshooting).

## Microphone Setup on Windows

To use your microphone in BALVR on Windows you need to install **Virtual Audio Cable** (or equivalent software). However if Virtual Audio Cable is already installed but not working with BALVR **or if you encounter any issues**, it's worth following these steps to reinstall and configure it properly.

### **1. Install or Reinstall Virtual Audio Cable**
1. **Download** the latest Lite version of [Virtual Audio Cable](https://software.muzychenko.net/freeware/vac470lite.zip).
2. **Extract** the ZIP archive.
3. Open the extracted folder and run **"setup64.exe"** as administrator.

### **2. Configure Windows Sound Settings**
1. **Open** Windows Sound Settings (`Win + I` → "Sound").
2. **Under Output Devices**:
   - **Do not set any "Virtual Audio Cable" as the default output**, or you’ll hear yourself. Select your headphone or whatever you're using.

### **3. Configure BALVR**
1. **Open BALVR** and go to **Settings**.
2. Set **Headset Speaker** → **System Default**.
3. Set **Headset Microphone** → **Automatic** or **Virtual Audio Cable**.

## Advanced installation

### Installing app using Sidequest

* Install SideQuest on your PC and enable developer mode on the headset. You can follow [this guide](https://sidequestvr.com/setup-howto).
* Connect your headset to Sidequest. If you have Quest, Pico, and other compatible device download the BALVR app [here](https://sidequestvr.com/app/9)

### Manually installing BALVR streamer

There is also a portable version for the PC that requires more manual steps to make it work.

#### Windows

* Download `balvr_streamer_windows.zip` from the latest release [download page](https://github.com/AkaiMage/BALVR/releases/latest).
* Unzip into a path that contains only ASCII characters and has edit permissions without administrator rights.
* Run

#### Linux

* Download `balvr_streamer_linux.tar.gz` from the release [download page](https://github.com/AkaiMage/BALVR/releases/latest), extract it.
* Run `bin/balvr_dashboard`

### Arch Linux (AUR)

* Install `rustup` and a rust toolchain, if you don't have it: <https://wiki.archlinux.org/title/Rust#Arch_Linux_package>.
* Install [balvr](https://aur.archlinux.org/packages/balvr)<sup>AUR</sup> (stable, amdgpu), or [balvr-nvidia](https://aur.archlinux.org/packages/balvr-nvidia)<sup>AUR</sup> (stable, nvidia), or [balvr-git](https://aur.archlinux.org/packages/balvr-git)<sup>AUR</sup>(nightly, unstable)
* Install SteamVR, **launch it once** then close it.
* Run `balvr_dashboard` or BALVR from your DE's application launcher.

### Flatpak

For Flatpak users, refer to the instructions [here](https://github.com/alvr-org/ALVR/wiki/Installing-ALVR-and-using-SteamVR-on-Linux-through-Flatpak)

## Advanced usage

### Use BALVR together with third-party drivers

By default BALVR disables other SteamVR drivers before starting. Among these drivers there is [Driver4VR](https://www.driver4vr.com/) for full body tracking. BALVR disables these drivers to maximize compatibility with every PC setup. You can disable this behavior by manually registering the BALVR driver. Go to the `installation` tab and click on `Register BALVR driver`. The next time you launch BALVR you will be able to use the other drivers concurrently.

### Launch BALVR together with SteamVR

You can skip the BALVR Dashboard and open BALVR automatically together with SteamVR.

**Note:** You can only do that while SteamVR is not already running. Otherwise driver might be unregistered on shutdown.

Open BALVR, go to the `Installation` tab and click on `Register BALVR driver`.

### Connect headset to PC via a USB Cable

Check out the guide [here](https://github.com/alvr-org/ALVR/wiki/ALVR-wired-setup-(ALVR-over-USB)).
