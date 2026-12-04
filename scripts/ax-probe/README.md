# ax-probe

`ax-probe` shows what the focused text field of an app gives to macOS
Accessibility, as Handy's in-place capture (`src-tauri/src/dictionary_capture.rs`)
sees it. Use it when capture misses edits in an app, before you change the
capture code.

It prints shapes only: bundle id, roles, attribute names, lengths, offsets,
error codes, and notification counts. It never prints the text of the field.

## Run

The terminal that runs it needs Accessibility permission.

```bash
swift scripts/ax-probe/ax-probe.swift --delay 5 --watch 15 --marker zebra
```

1. Start the command.
2. In 5 seconds, click in the text field of the target app and type `zebra`.
3. For the next 15 seconds, edit the field: fix a word, then send if it is a
   chat app.

Options:

- `--delay N`: seconds to switch to the app.
- `--watch N`: count `AXValueChanged` notifications while you edit.
- `--marker WORD`: print where the word stands relative to the caret.
- `--manual-ax`: if there is no focused element, set `AXManualAccessibility`
  (Electron apps) for the test, try again, then set it back.

## Read the result

| Output                                | Meaning for capture                                                   |
| ------------------------------------- | --------------------------------------------------------------------- |
| `focused element: NONE`               | Capture counts the paste as `skip_no_element`.                        |
| `AXSelectedTextRange: err` not `0`    | No caret: capture cannot anchor (`skip_no_range`).                    |
| `AXValueChanged notifications: 0`     | The app sends no change events: capture uses its polling fallback.    |
| Marker offset far from `0`            | The caret is not where the text is: alignment can fail (`unaligned`). |
| `lines ending in 2+ spaces` above `0` | The app pads lines (terminals): capture must ignore layout.           |

Capture counts each outcome per app in the `counters` table of
`dictionary.db` (names like `skip_no_element@<bundle id>`). The Correction Lab
in Debug mode lists the top apps.
