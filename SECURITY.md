# Security policy

## Reporting a vulnerability

Report privately through GitHub private vulnerability reporting: use **Report a vulnerability** on this repository's
**Security** tab. Do not open a public issue or pull request for a vulnerability.

Include the affected version, the steps to reproduce the problem, and what an attacker gains. A problem in Reeve
itself belongs in the [Reeve repository](https://github.com/reeve-iot/reeve/security).

## Supported versions

Security fixes go into the newest release.

## Before you set it up

- **The devices take the password of your TP-Link account.** The same password opens the account in the cloud and every
  device in it. Reeve stores the e-mail and the password encrypted, as secret fields. The plugin sends neither of them to
  anyone: it proves to the device that it knows them, and only then exchanges messages. It writes neither to the log nor into
  a message, and it never contacts the internet.
- The firmware of a device and the option Third-Party Compatibility of the Tapo app decide the login. With the option on, a
  device uses an older login, and **anyone who reaches the device on the network can ask it for a hash and try out passwords
  against it**, as can anyone who records a login, and read recorded messages once a password fits. With the option off, a
  device with current firmware uses a login that gives a listener nothing to try. Someone who poses as a device can test
  one password with each login the plugin tries there, which are fewer than ten in half an hour for all addresses together,
  plus up to three in half an hour at each address of a device of yours that somebody takes over.
- Announcements prove nothing. Someone on the network can answer the search and make the plugin try to sign in at their
  address, also with the older login. Without the password such an answer is refused, and nothing further is sent to it. The
  plugin connects only to addresses in a network of its own machine and to the listed ones; with **Listed addresses only**, to
  the listed ones alone. It refuses loopback, link-local, shared, multicast and reserved addresses.
- The plugin notes failed logins in the storage of Reeve, with 4 bits of a salted hash of the account to notice a change of it: a
  change goes unnoticed in 1 of 16 cases, and then the wait stays as it is.
- Whoever knows the account and reaches the devices controls them, and can imitate one towards Reeve.

## What an operator must do

- Keep the devices and Reeve on a network that only trusted people and devices can use.
- Use a long password for the TP-Link account that you use nowhere else.
- Turn Third-Party Compatibility off when no other program needs it (Tapo app: Me, Third-Party Services).
- After a change of the password, enter the new one in Reeve soon. A device locks itself after a number of failed logins.
- Install the newest release.
