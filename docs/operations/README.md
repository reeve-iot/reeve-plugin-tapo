# Operations

## Requirements

- A Reeve host with Reeve SDK 1.16.0 support, on x86-64 or arm64. Reeve refuses to install a release whose
  `minSdkVersion` is above its own SDK version.
- Access to `ghcr.io`, from which the backend pulls the plugin.
- The devices set up in the Tapo app, with current firmware, and the TP-Link account they were set up with.
- The devices reachable from the process that runs the plugin: UDP port 20002 for the search, and the TCP port each device
  names in its answer, which is 80.

## Installation

Install **TP-Link Tapo** from the plugin marketplace in Reeve, then add an instance under Integrations. One instance serves
all devices of the account; add another instance for the devices of another account, and list the addresses of each.

Each release publishes the plugin as the OCI artifact `ghcr.io/reeve-iot/reeve-plugin-tapo:<version>`, signed with the
Reeve publisher key (signer label `reeve`), which Reeve trusts out of the box. It holds the program for `linux-x64` and
`linux-arm64`, each with its third-party notices.

The plugin needs the permission `storage`. It remembers there which devices refused a login and must be left alone for a while,
so that a restart or another replica does not make a device lock itself, and which devices it served in the last 30 days, so
that one that is off at the start is reported as offline. Without the permission it signs in to no device.

The plugin opens its own connections to the devices, which are not subject to the host's outbound HTTP host list. It checks
each address itself: a device has to be in a network of this machine or in the list of addresses, and loopback, link-local,
shared (100.64.0.0/10), multicast and reserved addresses are always refused. It uses no proxy, follows no redirect, and never
connects to the internet.

## Configuration

| Key | Type | Required | Default | Meaning |
|---|---|---|---|---|
| `email` | Text, secret | yes | | The e-mail of the TP-Link account. |
| `password` | Password, secret | yes | | The password of the account. Upper and lower case count. |
| `discovery` | Select | no | `search` | `search` looks for devices by broadcast and asks the listed addresses too. `listed` contacts only the listed addresses. |
| `addresses` | Text | no | | Up to 64 IPv4 addresses or host names, separated by commas. |
| `pollSeconds` | Integer | no | `5` | How often each device is asked for its state, from 2 to 3600 seconds. |

A wrong value makes the instance NotConfigured with a message that names the field. A message never contains the e-mail or
the password.

## When broadcasts do not reach the devices

A broadcast does not pass a router, a VLAN or the network of a container. Run the plugin on the devices' network, such as the
host network of a container, or enter the addresses of the devices and give the devices fixed addresses in your router.

## Devices and capabilities

The `sourceId` of a device is `tapo-` and its MAC address, and that of a device behind a hub is `tapo-` and its device id. Both
stay the same when the device gets another address or another name. The name is the one in the Tapo app.

| In Reeve | Fields | Commands |
|---|---|---|
| Outlet | one channel per socket, numbered from 1; `power` (W), `voltage` (V), `current` (A), `energy` (Wh) for the device and for each socket that measures | each channel on and off |
| Switch | channel 1 | on and off |
| Light | on and off, `brightness` (1–100 %), `colorTemperature` (K, in the range of the device), `color` | all of them |
| Sensor | `motionDetected`, `contactOpen`, `leakDetected`, `temperature` (°C), `humidity` (%), `batteryLevel` (%), `batteryLow` | |
| Thermostat | `currentTemperature`, `targetTemperature` (°C), `mode` (`heat`, `system_off`), `runningState` (`heat`, `idle`), `batteryLevel`, `batteryLow` | `targetTemperature` in whole degrees, `mode` |
| Button | the events `button.singleClick`, `button.doubleClick` and `raw` with `rotation` and the degrees; `batteryLevel`, `batteryLow` | |

- `energy` is the energy of the current day. The device starts again from zero at midnight.
- The values of a power strip are the sums of its sockets, and its voltage is that of the first socket.
- A light shows either its colour temperature or its colour, whichever is active. While it runs an effect it shows neither; a
  new colour or temperature ends the effect.
- Setting the brightness, the temperature or the colour of a light also switches it on. A command that switches a light off and
  sets one of them only switches it off.
- `system_off` turns the frost protection of a radiator valve on, which keeps the target temperature for later.
- A press reaches Reeve with the next poll. After more than 200 presses between two polls the older ones are missing, and the
  log says so. What was pressed while the plugin was not connected to the hub makes no event.
- A command succeeds when the device shows the wanted state. When the device accepts a command but keeps another state, the
  command fails and Reeve shows what the device reports.

## Health

| State | When |
|---|---|
| NotConfigured | a field is missing or wrong |
| Healthy | every device found answers; the message counts them. Also a replica that waits because another one holds the connections |
| Degraded | a device does not answer or refuses the login, a listed address does not answer or its name cannot be resolved, or the search failed. The message names up to three devices with their reasons |

| Message | What to do |
|---|---|
| it does not answer | Check the power and the Wi-Fi reception of the device, and its address when it is listed. |
| it rejected the TP-Link account | Correct the e-mail and the password. They are those of the account the device was set up with, also when the device is shared with another account. |
| it has locked itself after too many failed logins | Correct the e-mail and the password, and wait an hour. |
| it refused the login | For a Tapo device, turn Third-Party Compatibility off in the Tapo app (Me, Third-Party Services), or off and on again. For a Kasa device, use the plugin TP-Link Kasa. |
| Too many logins failed within half an hour | Correct the e-mail and the password. Without a change, new devices are signed in to again after half an hour. Devices that signed in within the last 30 days go on; one of them at a new address waits like a new device. |
| the login did not succeed | Check that the device works in the Tapo app. It is asked again after a quarter of an hour. |
| it is a Kasa device | Use the plugin TP-Link Kasa, and remove the address here. |
| the connection broke during the login | Nothing. A device that signed in before is asked again after a minute the first time, any other after a quarter of an hour. |
| the storage of Reeve, which has to note each login, cannot be written | Make room for the storage of Reeve. The plugin signs in to nothing before. |
| What the plugin noted about failed logins is damaged | Nothing. The plugin signs in again after an hour. |
| Grant the permission storage | Grant it on the permissions page of the plugin. |
| its firmware offers only the old login | Update the firmware in the Tapo app. |
| No devices found | Enter the addresses of the devices, see [above](#when-broadcasts-do-not-reach-the-devices). |

A device that rejects the account is asked again after half an hour, one that refuses the login after a quarter of an
hour, and one that locked itself after an hour. A restart does not shorten that. After a change of the e-mail or the password
every device is asked at once, except in 1 of 16 cases, in which the change goes unnoticed and the wait stays as it is.

## Replicas

One replica of the backend holds the connections to all devices. The others hand commands over to it. When it goes away, another
one takes over.

## Upgrades

Install the newer version from the marketplace. The configuration is in Reeve, and the devices report their state again after
the start. A release that needs a newer host says so in the [changelog](../../CHANGELOG.md); update Reeve first.
