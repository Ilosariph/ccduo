# ccduo — CharaChorder Duo for Linux

Two mice, two cursors on Wayland. A Rust port of
[CharaChorder/CC-Duo](https://github.com/CharaChorder/CC-Duo) (Windows, Python), built for
[niri](https://github.com/YaLTeR/niri). It should also run on other compositors that support
`zwlr_virtual_pointer_manager_v1` v2 and `zwlr_layer_shell_v1` (Sway, Hyprland, river, …).

- **merged**: both mice move one cursor, each at its own speed (2nd mouse 50% by default).
- **split**: the 2nd mouse drives its own cursor. That cursor is your XCursor theme pointer,
  mirrored. Its buttons click at the 2nd cursor (warp there, click or drag, warp back). A quick
  click is sent as one batch, so the real cursor doesn't visibly jump.
- **Two-mouse gestures**: move both mice at once to scroll, zoom, change volume, switch tabs,
  open the overview, split/merge or warp. There are 16 direction pairs, each mapped per profile.
- **Pins and warps**: invisible 3rd/4th cursors (pin 1st/2nd, warp 1st/2nd).
- **Profiles**: merged, split, merged-shift and split-shift. The split flag and the duo-shift
  flag pick the active one.
- **Ball mode** (CharaChorder trackballs): the 2nd ball scrolls by default; hold its middle
  button to switch it to moving a cursor and back (`[ball_mode]`, `ccduo ctl ball-mode`).
- **Hold to scroll**: hold a button on either mouse and its motion scrolls (`[hold_scroll]`).
- **F15–F24 hotkeys** as upstream (CCOS inputs), plus `ccduo ctl …` for niri binds and scripts.

## How it works

ccduo grabs the mice through evdev (`EVIOCGRAB`) and reads raw per-device deltas. It keeps both
cursor positions itself and places the real cursor through a per-output wlr virtual pointer,
using absolute motion. The 2nd cursor is a click-through layer-shell overlay surface. Keys and
wheel events are injected through one uinput device. On start, ccduo reads the current cursor
position from a transparent probe surface, so the cursor doesn't jump.

## Install (NixOS flake)

```nix
# flake inputs
ccduo.url = "github:Ilosariph/ccduo";

# NixOS configuration
imports = [ inputs.ccduo.nixosModules.default ];
programs.ccduo = {
  enable = true;
  users = [ "alice" ];   # adds to input + uinput groups (re-login needed)
  # service = true;      # systemd user service bound to graphical-session.target
};
```

Without NixOS: build with `nix build` or `cargo build --release`. Put your user in the `input`
group, make sure `/dev/uinput` is writable (`uinput` group or the `uaccess` udev tag), and run
`ccduo run`.

A Home Manager module (`homeManagerModules.default`, `services.ccduo.settings = { … }`) writes the
config file and a user service. Device permissions still need the NixOS module or the groups.

## Setup

```sh
ccduo list-devices                 # find your mice (prefer the /dev/input/by-id paths)
ccduo default-config > ~/.config/ccduo/config.toml
$EDITOR ~/.config/ccduo/config.toml   # set [devices] primary / secondary
ccduo run                          # or: systemctl --user start ccduo
```

Changes to the config are picked up automatically.

## Control

```
ccduo ctl toggle-split | split on|off
ccduo ctl toggle-shift | shift on|off
ccduo ctl warp-first | warp-second | pin-first | pin-second
ccduo ctl second-click left|right|middle [down|up]
ccduo ctl ball-mode scroll|move|toggle  # CharaChorder 2nd trackball
ccduo ctl move-to X Y  # move the real cursor (layout coords)
ccduo ctl resync      # re-learn cursor position (after using an un-grabbed touchpad etc.)
ccduo ctl reload | status | quit
```

niri binds example (if you'd rather not use the F15–F24 listener):

```kdl
binds {
    Mod+Ctrl+S { spawn "ccduo" "ctl" "toggle-split"; }
    Mod+Ctrl+D { spawn "ccduo" "ctl" "toggle-shift"; }
}
```

### Upstream hotkeys (`fkey_hotkeys = true`)

| Key | Action | Key | Action |
|-----|--------|-----|--------|
| F15 | split / merge | F20 | pin 2nd (on release) |
| F16 | duo shift | F21 | 2nd left click (hold = drag) |
| F17 | warp 1st | F22 | 2nd right click |
| F18 | warp 2nd | F23 | 2nd middle click |
| F19 | pin 1st (on release) | F24 | (placeholder, unused) |

Keyboards are only listened to, not grabbed, so the F-keys still reach niri and the apps.

## Gestures

![Default gestures](docs/gestures.gif)

Rows are named `<secondary direction>-<primary direction>`. Defaults (merged and merged-shift):

| Row | Action | Row | Action |
|-----|--------|-----|--------|
| north-north | scroll up | north-south | split/merge |
| south-south | scroll down | south-north | change app (niri overview) |
| west-west / east-east | scroll left/right | west-east / east-west | zoom in/out (Ctrl+wheel) |
| east-north / east-south | volume up/down | north-east / north-west | next/prev tab (Ctrl+(Shift+)Tab) |
| west-north | change app | west-south | show desktop (unset on Linux) |
| south-east / south-west | warp 1st / 2nd | | |

In the split profile, north-south merges again, east-east is warp 1st (merge at the 1st cursor) and
west-west is warp 2nd (merge at the 2nd). In split-shift every row
is unset. Thresholds, accumulators and cooldowns are ported 1:1 from upstream (`src/gestures.rs`).

## Differences from upstream

- Config file + CLI instead of the Win32 settings window and tray icon.
- Secondary mouse buttons click at the 2nd cursor in split mode. Upstream sends them to the
  primary cursor; set `secondary_buttons_at_ghost = false` for that behaviour.
- The 2nd cursor uses your cursor theme, mirrored, instead of the bundled image. Theme and size
  come from niri's `cursor { }` config (niri default: "default", 24), else `$XCURSOR_THEME` /
  `$XCURSOR_SIZE`, unless `[ghost] theme/size` are set.
- north-south also merges in the split profile (upstream: only the warp gestures merge there).
- Win+Tab and Win+D map to configurable actions: niri IPC, a key combo or a command.
- The ring/shockwave animations are not implemented yet.
- Movement uses raw device deltas: compositor pointer acceleration (and kernel accel like
  yeetmouse, which a grab bypasses) doesn't apply to grabbed mice (upstream behaves the same).
  ccduo's own `[accel]` section applies a curve to the grabbed mice (yeetmouse's "jump" mode,
  same parameter names).
  With `grab_other_mice = false`, other mice stay with the compositor, keep their
  acceleration, and ccduo follows their motion. This is exact with a flat accel profile at
  speed 0. Touchpads aren't followed and desync the tracked position: run `ccduo ctl resync`
  after using one.

## License

Adapted from [CharaChorder/CC-Duo](https://github.com/CharaChorder/CC-Duo) by CharaChorder: its
behaviour, gesture algorithm, constants and defaults were reimplemented in Rust for
Linux/Wayland. All code was rewritten. Not endorsed by CharaChorder.

Distributed under the same **CharaChorder BY-SA-CR License** ([LICENSE.md](LICENSE.md)), as the
ShareAlike clause requires. Non-commercial use is free; commercial use needs written permission
from CharaChorder.
