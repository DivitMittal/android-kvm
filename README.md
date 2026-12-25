<div id="top">
  <div align="center">
    <h1>android-kvm</h1>
    <strong>USB Android software KVM for keyboard and mouse sharing, backed by <a href="https://github.com/Genymobile/scrcpy">scrcpy</a>.</strong>
  </div>
</div>

<div align="center">
    <a href="https://github.com/DivitMittal/android-kvm">
        <img src="https://img.shields.io/github/repo-size/DivitMittal/android-kvm?style=for-the-badge&logo=github" alt="repo-size"/>
    </a>
    <a href="https://github.com/DivitMittal/android-kvm/blob/main/LICENSE">
        <img src="https://img.shields.io/static/v1.svg?style=for-the-badge&label=License&message=GPL--3.0--or--later&logo=unlicense" alt="license"/>
    </a>
</div>

---

<div align="center">
    <a href="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-check.yml">
        <img src="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-check.yml/badge.svg" alt="Nix Flake Check"/>
    </a>
    <a href="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-lock-update.yml">
        <img src="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-lock-update.yml/badge.svg" alt="Update Flake Lock"/>
    </a>
</div>

---

## Contents

- [Model](#model)
- [Data path](#data-path)
- [Guarantees](#guarantees)
- [Platforms](#platforms)
- [Operation](#operation)
- [Constraints](#constraints)
- [License](#license)

---

## Model

An edge-triggered software KVM that treats an Android device as an adjacent
display. Host input is captured at the compositor or OS layer and injected as
virtual HID devices over [ADB](https://developer.android.com/tools/adb), with no app installed on the device. It keeps
[lan-mouse](https://github.com/feschber/lan-mouse)'s interaction model and
replaces the peer with [scrcpy](https://github.com/Genymobile/scrcpy)'s control
channel.

## Data path

```mermaid
flowchart LR
  cap["host capture<br/>lan-mouse crates"] --> sw{"outward swipe<br/>past threshold"}
  sw -- "no" --> host["host keeps input"]
  sw -- "yes" --> focus["Android focus"]
  focus --> hid["UHID reports"] --> sock["scrcpy control socket"] --> dev["Android"]
  focus --> vp["virtual pointer bounds"] -- "return edge" --> host
  aud["audio-only scrcpy"] -. "optional" .-> host
```

- **Direct protocol implementation.** The daemon starts the scrcpy server itself, owns the control socket, and serialises [UHID](https://docs.kernel.org/hid/uhid.html) create, input and destroy messages with its own report descriptors.
- **Dead reckoning.** Android does not report its pointer position, so a bounded virtual pointer tracks it for return-edge detection.
- **Split audio.** Playback uses a second, control-less process, so it cannot contend for input.

## Guarantees

- Resting at an edge never transfers focus. Activation needs deliberate outward motion.
- Capture is released even when device-side cleanup fails.
- The device's stay-awake setting is restored to its previous value, including when it was unset.
- Commands are spawned with discrete arguments and never through a shell string.

State transitions, wire encoding and cleanup are unit-tested against fake capture
and device backends.

## Platforms

| Host | Capture backend | Packaging |
| --- | --- | --- |
| Linux, Wayland | Layer shell or the [input-capture portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.InputCapture.html) | Nix |
| Linux, X11 | X11 | Nix |
| macOS | Native, needs Accessibility and Input Monitoring | Nix, Intel and Apple Silicon |
| Windows | Native | Cargo only |

## Operation

```sh
nix run github:DivitMittal/android-kvm -- check              # dependencies
nix run github:DivitMittal/android-kvm -- daemon --dry-run   # preview, no capture
nix run github:DivitMittal/android-kvm -- daemon
```

The flake exports a package and a [Home Manager](https://github.com/nix-community/home-manager) module. Options are listed in the
[configuration reference](https://github.com/DivitMittal/android-kvm/wiki/Configuration).

## Constraints

- One device per daemon. `adb` and `scrcpy` must be present on the host.
- Key rollover is limited to the six-key boot-style report.
- The control protocol is internal to scrcpy and tied to the installed version.

## License

GPL-3.0-or-later, inherited from the lan-mouse capture crates.

<div align="right">

[![][back-to-top]](#top)

</div>

[back-to-top]: https://img.shields.io/badge/-BACK_TO_TOP-151515?style=flat-square&color=purple
