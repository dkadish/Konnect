# Hierarchy net fixture

A five-sheet project for audits whose answer depends on more than one sheet.
`sensor.kicad_sch` is used twice, as SensorA and SensorB.

The sheets were generated with abbreviated symbol definitions and then saved by
KiCad 10.0.8 (`kicad-cli sch upgrade --force`). What is committed is KiCad's
serialization.

## KiCad's own netlist

```text
kicad-cli sch export netlist --output hierarchy_nets.net hierarchy_nets.kicad_sch
```

| Net | Pins | What it is for |
|---|---|---|
| `+3V3` | C1.1 C2.1 R1.1 R2.1 R4.1 R5.1 R6.1 R7.1 TP1.1 U3.1 U4.8 | global power symbol on every sheet, capacitors on Supply only |
| `/SensorA/VDD_S` | C3.1 C4.1 C5.1 U1.8 U2.8 | sheet pins: `VDD_ANA` in Supply, `VDD_S` in both sensors |
| `/SensorA/OUT`, `/SensorB/OUT` | R6.2 U1.1, R7.2 U2.1 | a local label on a reused sheet is two nets |
| `SDA`, `SCL` | R4.2 U3.6, R5.2 U3.7 | global labels, pull-ups on the root |
| `/D0`, `/D1` | R1.2 U3.3, R2.2 U3.4 | through bus entries and the bus sheet pin `D[0..1]` |
| `/Digital/FLASH_IO3` | U3.5 U4.7 | flash pin `~{HOLD}/~{RESET}/IO3` used as data |
| `/LONE` | R3.1 | a real single-pin net |
| `GND` | C1.2 C2.2 C3.2 C4.2 C5.2 R3.2 U1.4 U2.4 U3.2 U4.4 | |

KiCad's ERC reports `label_dangling` for the label `ORPHAN` on Digital and
`isolated_pin_label` for `LONE`.
