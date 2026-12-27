# Accessibility

Dirigent should be usable with the keyboard, at any text size, and without relying on motion.

## What works

- **Keyboard:** sessions, panels, search and git actions have [shortcuts](../README.md#shortcuts), and the command
  palette (Ctrl+Shift+P) lists commands by name.
- **Size:** Ctrl+= / Ctrl+- zoom the whole interface, or the font of the terminal in use. Settings → Appearance changes
  the fonts and the density.
- **Contrast:** a High contrast theme is built in. Tests hold every built-in theme to 4.5:1 for text and 3:1 for faint
  text, such as placeholders, and for marks.
- **Motion:** animations are short and never loop; the system's reduce-motion setting turns them off.

## Known limitations

- **Screen readers:** the interface has no labels or roles for them yet, so it can't be used with one.
- **Tab** doesn't move through every button; some controls are only reachable with the mouse.
- Your own themes and accent color aren't checked for contrast.

## Reporting a barrier

[Open an issue](https://github.com/jakuubkoo/Dirigent/issues/new/choose) with what you were trying to do, your platform
and any assistive technology you use. Barriers are treated as bugs.
