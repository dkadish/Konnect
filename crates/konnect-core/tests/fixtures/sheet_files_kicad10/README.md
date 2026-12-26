# Sheet file reference fixture

A one-project hierarchy whose sheets live in different folders, with a board
that names them. No part of it comes from a user design.

```text
demo.kicad_sch                 R1       (footprint sheetfile demo.kicad_sch)
├─ Mid      sub/mid.kicad_sch  R2       (sub/mid.kicad_sch)
│  └─ Leaf  deep/leaf.kicad_sch R3      (deep/leaf.kicad_sch)
├─ Strip A  strip.kicad_sch    R4       (strip.kicad_sch)
└─ Strip B  strip.kicad_sch    R5       (strip.kicad_sch)
```

## Provenance

The sheets were assembled from KiCad's stock `Device:R` symbol and KiCad-saved
sheet blocks, the board from a two-pad footprint. KiCad 10.0.8 then re-saved
every file:

```text
kicad-cli sch upgrade --force <each .kicad_sch>
kicad-cli pcb upgrade --force demo.kicad_pcb
```

## KiCad's own answer

The board's `path` and `sheetfile` values are what KiCad resolves for each
symbol in `kicad-cli sch export netlist demo.kicad_sch` (`sheetpath` `tstamps`
plus the symbol's UUID, and the `Sheetfile` property), which is what Update PCB
from Schematic copies into a footprint.

A `Sheetfile` value is the text of the sheet symbol that places the sheet,
unchanged: relative to the folder of the **parent sheet's file**. For a sheet
placed on the root that is also relative to the project folder; for a nested
one it is not. R3's is `deep/leaf.kicad_sch`, although the file is
`sub/deep/leaf.kicad_sch`. Rewriting the Leaf symbol's text to
`../sub/deep/leaf.kicad_sch` makes the netlist say exactly that. Symbols on the
root carry the root file's name.
