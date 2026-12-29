# `untouched_items_kicad10.kicad_sch` (dkadish/Konnect#7)

One sheet with each kind of item an edit should leave alone: a symbol with
`(fields_autoplaced yes)`, two texts with `exclude_from_sim`, wires, a junction,
a label, a sheet with a pin, and a `lib_symbols` entry.

Built from `konnect-core`'s `junction_sheet_pin.kicad_sch` by adding the second
wire, the texts and the label, then rewritten by `kicad-cli sch upgrade --force`
(KiCad 10.0.8, macOS), so the committed text is eeschema's own output.

It has LF line endings. The tests derive the CRLF form that KiCad writes on
Windows by replacing each line ending.
