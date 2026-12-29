# Buses joined by name, and stacked labels

A root and two sheets, `Left` and `Right`, with no bus entry anywhere. Each sheet
puts the member names on its pins and the bus name, alone, on a hierarchical
label. `bus_by_name.kicad_pro` holds the bus alias `SPI`.

The sheets were generated with abbreviated symbol definitions and then saved by
KiCad 10.0.8 (`kicad-cli sch upgrade --force`). What is committed is KiCad's
serialization.

## KiCad's own netlist

```text
kicad-cli sch export netlist --output bus_by_name.net bus_by_name.kicad_sch
```

| Net | Pins | What it is for |
|---|---|---|
| `/Left/S` | J11 J21 | a net label and a hierarchical label at one point, no wire |
| `/Left/D0` | J12 J22 | vector bus; called `E[0..3]` on Right, joined by position |
| `/Left/D1` | J13 J23 J31 | as `D0`, and by name to the root, from the sheet pin |
| `/Left/D2` | J14 J24 | |
| `/Left/D3` | J15 | a bus member that really has one pin |
| `/I2C1.SDA`, `/I2C1.SCL` | J16 J25, J17 J26 | group bus; two labels on the root, no bus line |
| `/Left/CK`, `/Left/CS0`, `/Left/CS1` | J18 J27, J19 J28, J110 J29 | group bus `{SPI}` through the alias |
| `/Right/ALONE` | J210 | a real single-pin net |

## KiCad's own ERC

```text
kicad-cli sch erc --severity-all bus_by_name.kicad_sch
```

- `label_dangling`: `NOWHERE`, and both `DEAD` labels, which are at one point but
  reach no pin.
- `isolated_pin_label`: `D3` and `ALONE`.
- Nothing for the stacked `S` labels or for the bus names.

With the root's `{SPI}` bus cut in two, the netlist has `CK`, `CS0` and `CS1`
once for each sheet: two sheet pins of one name do not join by name.
