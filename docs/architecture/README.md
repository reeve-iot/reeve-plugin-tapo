# Architecture

## Structure

The plugin is a native program written in Rust with the [`reeve-plugin`](https://github.com/reeve-iot/reeve-sdk) crate.
Its artifact holds one executable for `linux-x64` and one for `linux-arm64`, and Reeve runs it in a process of its own.
The Cargo workspace has one package:

| Package | Role |
|---|---|
| `plugin` | the executable `reeve-tapo` |

It links the host's library `libreeve.so.1`, which Reeve puts beside the program and which the artifact does not
contain.

## Rules for contributors

- `reeve-plugin.json` carries the `declared` section, written by hand. Its configuration fields and the names that the
  plugin reads are the same.
- `pluginTypeId` in the manifest is the name given to `plugin("tapo")`, and `executable` is the name of the package in
  `plugin/`.
