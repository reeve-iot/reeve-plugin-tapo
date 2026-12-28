# Reeve Tapo

A [Reeve](https://github.com/reeve-iot/reeve) plugin for TP-Link Tapo plugs, power strips, wall switches, lights and hubs
with their sensors. It controls them directly over your home network, without the TP-Link cloud.

Documentation and the product overview: [reeve-iot.dev](https://reeve-iot.dev).

The devices stay in the Tapo app, and changes made there or at the device show up in Reeve as well. The plugin signs in to
each device with the **TP-Link account** the device was set up with, whether the option Third-Party Compatibility of the
Tapo app is on or off.

## Supported devices

| Devices | In Reeve |
|---|---|
| Plugs, such as P100, P105 and P115 | outlet; with power, voltage, current and the energy of the day when the plug measures |
| Power strips, such as P300 and P304M | outlet with one channel for each socket, and the measurements of each |
| Wall switches, such as S500 | switch |
| Wall dimmers, such as S500D | light with brightness |
| Bulbs and light strips, such as L510, L530 and L900 | light with brightness, colour temperature and colour, as far as the device has them |

Behind a hub, such as the H100, each device appears on its own:

| Devices | In Reeve |
|---|---|
| Motion sensor T100, contact sensor T110, water leak sensor T300 | sensor |
| Temperature and humidity sensors T310 and T315 | sensor |
| Radiator valve KE100 | thermostat |
| Buttons S200B and S200D | button whose presses and turns are events |
| Wall switch S210 | switch |

## Requirements

- A Reeve host with Reeve SDK 1.16.0 support, on x86-64 or arm64.
- The devices set up in the Tapo app, with current firmware.
- The e-mail and the password of the TP-Link account they were set up with.
- The devices reachable from Reeve. When broadcasts do not reach them, as behind a VLAN or in Kubernetes, the plugin needs
  the address of each device.

## Installation

Install **TP-Link Tapo** from the plugin marketplace in Reeve, then add an instance under Integrations and enter the e-mail
and the password. One instance serves all devices of the account. To add the repository by hand, use the OCI reference
`ghcr.io/reeve-iot/reeve-plugin-tapo`.

Read [Before you set it up](SECURITY.md#before-you-set-it-up) first: the devices take the account's own password.

## Trying it without a device

With Rust installed through `rustup`, on Linux:

```bash
cargo build -p tapo-simulator
sudo target/debug/tapo-simulator P110@192.0.2.40
```

This plays a plug at an address of the machine it runs on. An instance on another machine of the network finds it with the
e-mail `tapo@example.com` and the password `simulator`. `H100` in place of `P110` plays a hub with sensors.

## Documentation

- [Operations](docs/operations/README.md): configuration, networks without broadcasts, capabilities, health, upgrades.
- [Architecture](docs/architecture/README.md): how the plugin works.
- [Contributing](CONTRIBUTING.md): building, testing and releasing.

## Licence

MIT, see [LICENSE](LICENSE). The released artifact carries the notices of the third-party packages it contains, see
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md). TP-Link and Tapo are trademarks of their owner; this project is not
affiliated with TP-Link.
