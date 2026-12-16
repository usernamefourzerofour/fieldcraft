# Importing Ansys Engineering Data

Open **Materials → Import Ansys XML** and browse to a UTF-8 Engineering Data XML file.
Use the XML file in a Workbench project's `dp0/SYS/ENGD` folder or a MatML library exported by Engineering Data.
The source stays unchanged. Never share proprietary XML with a public issue or repository.

Leave **Source material** empty for the entire library or enter an exact material name.
By default FieldCraft replaces spaces and punctuation with underscores, prefixes numeric names with N and truncates long names to the model limit. The report retains the original name.
Use **New name** to rename one material. A conflict with an existing name cancels the command.
Review omissions before enabling **Allow partial import**. Check the resulting material definitions and assign them to sections.
For orthotropic materials, check that the section axes correspond to the source material axes.

The same command works from a CLI script or MCP.

```json
[
  {
    "command": "model.material.import_ansys",
    "params": {
      "path": "EngineeringData.xml",
      "material": "Example alloy",
      "name": "Bracket_alloy"
    }
  }
]
```

The reply gives source and target names, SI properties and warnings. Numeric values use each parameter's unit qualifier, falling back to MatML metadata. FieldCraft display units do not change the import.

| Property | Interpretation |
| --- | --- |
| Elasticity | Isotropic E and Poisson's ratio or nine orthotropic constants. Pair order is XY, XZ, YZ. |
| Density, specific heat, isotropic conductivity | Constants or strictly increasing temperature tables. For analyses using constants the value comes from 20 °C, with linear interpolation and the nearest endpoint outside the range. Accept the warning to use this assumption. |
| Thermal expansion and orthotropic conductivity | Constant isotropic or directional values. Expansion uses the zero-strain temperature. A missing reference requires acceptance of 0 °C. |
| Tensile strengths | Yield and optional ultimate strength for post-processing. These do not activate plasticity. |
| Bilinear isotropic hardening | For isotropic E and tangent modulus Et, the plastic strain modulus is Et / (1 − Et/E). |

Unsupported properties such as fatigue and composite failure data require explicit acceptance of omissions. Unsupported tables in recognised fields, invalid units and invalid material constants stop the import even with partial import enabled. A single temperature row supplies a constant. Check the applicability of the source data for your analysis. XML files are limited to 32 MiB and 500,000 nodes.

## Verification

Run `cargo test -p fieldcraft-engine cmd::ansys` and `cargo test -p fieldcraft-ui-egui ansys_picker`.
For a local interoperability check create a synthetic isotropic material in Workbench with E = 123456 MPa, Poisson's ratio = 0.321 and density = 4321 kg/m³.
Save the project and import that material by name. Check the reply for 123456000000 Pa, 0.321 and 4321 kg/m³, save the model and reopen it.

### Verification record, 16 December 2026

This document is visible to anyone with access to the repository. The Windows test build at `ba230d6` was checked using Workbench 2026 R1 project XML. The isotropic example above returned the same SI properties in the mm-tonne, metre-kg and inch-lbf display systems. All three models reopened and rejected duplicate imports. The orthotropic example returned E = [80, 50, 40] GPa, Poisson's ratios [0.21, 0.22, 0.23] and shear moduli [15, 14, 13] GPa in FieldCraft order. The XML listed YZ before XZ. Resolving by label preserved the directions.

Local checks also exercised thermal properties, a bilinear material and explicit acknowledgement of unsupported data. The file picker was tested with an automated chooser. The checks cover data transfer, not solver equivalence. Retest both project XML and library XML after changes to units or material definitions. Keep third-party material files outside this repository.
