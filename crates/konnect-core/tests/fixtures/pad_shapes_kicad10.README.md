# Pad chamfer, corner-radius and rotation footprints

The same made-up footprint before and after a set of pad edits, each written by
KiCad, used to check that `edit_footprint_pad` writes chamfers, corner radii
and rotations as KiCad does.

## Provenance

Both files were written by `kicad-cli fp upgrade --force` from KiCad 10.0.8 on
macOS, from hand-written sources that differ only in the pads. Nothing was
edited afterwards, and the repository stores the directory `-text`.

| Fixture | Pads | SHA-256 (first 16) |
|---|---|---|
| `pad_shapes_kicad10.kicad_mod` | the starting state | `994ac9cc66e57d91` |
| `pad_shapes_edited_kicad10.kicad_mod` | pads 1 to 4 edited, pad 5 the same | `a027a6fe07b49c94` |

## What they show

- A chamfered pad has the shape token `roundrect` and carries
  `(roundrect_rratio …)`, `(chamfer_ratio …)` and `(chamfer …)`, in that order,
  after `(layers …)` and `(remove_unused_layers …)` and before any margins.
- A pad without chamfered corners has neither chamfer token.
- A rotation of 0 is written by leaving the third value of `(at …)` out.
- KiCad gives the Datasheet and Description fields new UUIDs on each save, so
  tests compare the pads with KiCad's and require everything else to be
  unchanged from the input.
