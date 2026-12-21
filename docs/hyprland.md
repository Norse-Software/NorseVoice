# Norse Voice on Hyprland (and KDE / GNOME)

The Wayland app-id is `norse-voice` (D1). That is the window class matched by window rules. You can
verify it on your system with `hyprctl clients` while the app is running (check the `class` and
`title` fields).

Norse Voice draws a transparent canvas for its main window. Hyprland can blur what is behind
transparent windows, so blur is purely a compositor setting — the app does not need to do anything
itself.

## Blur Behind the Transparent Canvas

Enable blur globally (if not already enabled) in `hyprland.conf`:

```ini
decoration {
    blur {
        enabled = true
        size = 8
        passes = 2
        # Important for transparent windows: apply blur even where alpha is low.
        ignore_opacity = true
    }
}
```

Hyprland blurs transparent windows as soon as blur is enabled globally (`decoration:blur`), so
**Norse Voice does not need its own rule to get blur**. The rules below are only for fine-tuning.
The syntax is checked against the Hyprland wiki for 0.53 (new `windowrule` syntax, changed autumn
2025); it has not been tested against a running Hyprland instance.

Newer syntax (0.53 and later): the `match:` condition comes first, followed by the effect. Boolean
switches take an explicit value (`on`):

```ini
# Disable blur for Norse Voice only (if you prefer no blur):
windowrule = match:class ^(norse-voice)$, no_blur on
```

`ignore_alpha` only applies to layers, not regular windows. What controls how transparent a pixel
can be before blur is skipped on windows is `ignore_opacity` inside `decoration { blur { ... } }`
(see above).

Older syntax (before 0.53) does the same like this:

```ini
windowrulev2 = noblur, class:^(norse-voice)$   # only if you want to disable blur
```

Window rule syntax has changed across Hyprland versions. Check `hyprctl version` and the Hyprland
wiki for your version if a rule does not take effect.

## Mini, Prompter, and Soundboard Windows: Floating and Sizing

Secondary windows share the `norse-voice` app-id (`class`), and each has its own `title` (check
with `hyprctl clients`):

* Main window: `Voice` (transparent canvas)
* Mini window (`norse-voice --mini`): `Voice mini` (360×148, opaque)
* Teleprompter pop-out window: `Voice Prompter` (default 960×540, opaque black, `F11` for
  fullscreen)
* Soundboard pop-out window: `Voice Soundboard` (default 520×460, opaque)

The mini window (mute and gain, 360×148) should float instead of being tiled:

```ini
windowrule = match:class ^(norse-voice)$, match:title ^(Voice mini)$, float on
windowrule = match:class ^(norse-voice)$, match:title ^(Voice mini)$, size 360 148
windowrule = match:class ^(norse-voice)$, match:title ^(Voice mini)$, pin on
```

To position it, add a `move` rule with two expressions (check the Hyprland wiki for variables
supported by your version).

Older syntax (before 0.53):

```ini
windowrulev2 = float, class:^(norse-voice)$, title:^(Voice mini)$
windowrulev2 = size 360 148, class:^(norse-voice)$, title:^(Voice mini)$
windowrulev2 = pin, class:^(norse-voice)$, title:^(Voice mini)$
```

You can also float the popped-out Soundboard or Prompter windows in the same way using their
titles:

```ini
windowrule = match:class ^(norse-voice)$, match:title ^(Voice Soundboard)$, float on
windowrule = match:class ^(norse-voice)$, match:title ^(Voice Prompter)$, float on
```

The main window can float as well (`float on`) if you prefer not to tile it — match
`match:title ^(Voice)$` to target only the main window.

## Tray in Waybar

The tray icon uses StatusNotifierItem (D-Bus), not legacy XEmbed. Waybar supports it with the
`tray` module:

```jsonc
"modules-right": ["tray", "clock"],
"tray": {
    "icon-size": 18,
    "spacing": 8
}
```

* The icon name is `norse-voice-symbolic` (and `norse-voice-muted-symbolic` when the microphone is
  muted, plus recording/paused variants while a Recording Studio take is open). The icons are
  symbolic and pick up colours from your icon theme, so they match your Waybar style.
* The tray icon works even when the main window is closed because `norse-voiced` runs in the
  background (D3). Enable the service with `systemctl --user enable --now norse-voiced`. Without
  systemd: `exec-once = norse-voiced`.
* The app sets up tray autostart on first launch (D15). With uwsm (where `graphical-session.target`
  is active), it enables `norse-voice-tray.service`. Without uwsm, Hyprland does not read XDG
  autostart files; in that case the app starts the tray whenever you open it, and if you want it
  from login, add `exec-once = norse-voice --tray` to `hyprland.conf`. The tray icon stays hidden
  until a supported microphone is connected (or a Recording Studio take is open).
* If no icon appears, verify that Waybar was built with tray support and that no other tray (such
  as an older `stalonetray`) owns the selection.

## KDE Plasma

* Transparency works. Enable background blur in **System Settings → Window Management → Window
  Rules**: add a rule matching window class `norse-voice` and set **Background blur** to **Force:
  Yes**. Ensure the **Blur** desktop effect itself is enabled under **Desktop Effects**.
* The tray icon works out of the box (StatusNotifierItem).

## GNOME

* Transparency works, but Mutter has no blur behind regular windows, so the canvas renders
  transparently without blur.
* GNOME does not show tray icons without an extension. Install an AppIndicator/StatusNotifierItem
  extension (such as *AppIndicator and KStatusNotifierItem Support*) to get the tray icon.
  Everything else — window, CLI, and service — works without it.

## Other Compositors

Sway and other wlroots compositors: transparency works; blur is only available in forks such as
SwayFX. The tray icon follows the same Waybar setup as above.
