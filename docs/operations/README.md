# Operations

## Requirements

- A Reeve host with Reeve SDK 1.16.0 support, on x86-64 or arm64. Reeve refuses to install a release whose
  `minSdkVersion` is above its own SDK version.
- Access to `ghcr.io`, from which the backend pulls the plugin.

## Installation

Install **TP-Link Tapo** from the plugin marketplace in Reeve, then add an instance under Integrations.

Each release publishes the plugin as the OCI artifact `ghcr.io/reeve-iot/reeve-plugin-tapo:<version>`, signed with the
Reeve publisher key (signer label `reeve`), which Reeve trusts out of the box. It holds the program for `linux-x64` and
`linux-arm64`, each with its third-party notices.

The plugin asks for no permissions.

## Health

An instance that runs reports Healthy.

## Upgrades

Install the newer version from the marketplace. A release that needs a newer host says so in the
[changelog](../../CHANGELOG.md); update Reeve first.
