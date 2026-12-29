# Stacked labels

Labels that touch nothing but another label at the same point, on `Bare` and
`Middle`. The root wires the sheet pins of one name together. Generated, then
saved by KiCad 10.0.8 (`kicad-cli sch upgrade --force`).

`kicad-cli sch erc --severity-all` gives `label_dangling` for four labels, all
local and all on `Bare`:

| Stack | Pins of the net | Dangling |
|---|---|---|
| `RAIL` local + hierarchical, Bare | two, on Load | the local label |
| `PAIR` hierarchical twice, Bare | two, on Load | none |
| `WIDE` global twice, Bare | two, on Load | none |
| `MIXED` local + global, Bare | two, on Load | the local label |
| `DEAD` local twice, Bare | none | both |
| `NEAR` local + hierarchical, Middle | one on Middle, one on Load | none |
| `THRU` local + hierarchical, Middle | none on Middle; passes through it to Inner | none |

So a local label needs a pin on its own sheet, or a net that passes through that
sheet; a global or hierarchical label needs a pin anywhere.
