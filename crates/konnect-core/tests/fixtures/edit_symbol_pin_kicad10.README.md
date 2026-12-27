# Symbol library for `edit_symbol_pin`

A small library written by KiCad, used to check that `edit_symbol_pin` finds
one pin and changes nothing else in the file.

The symbols are made up for this test; none comes from a KiCad library:

- `GATE`: two gate units, each drawn in two body styles (so pins 1, 3, 4 and 6
  appear twice), and a third unit whose power pins 7 (hidden) and 14 are common
  to both body styles (`GATE_3_0`). Pin 1 has an alternate function in body
  style 1. The description contains parentheses and escaped quotes.
- `PART`: one unit, with two stacked pins that share the number 3.
- `GATE_ALT`: derived from `GATE` with `(extends …)`, so it has no pins of
  its own.

## Provenance

Written by `kicad-cli sym upgrade --force` from KiCad 10.0.8 on macOS, from a
hand-written source. Nothing was edited afterwards, and the repository stores
the directory `-text`, so the bytes are KiCad's.
SHA-256 (first 16): `ca4e2e1b5363950f`.
