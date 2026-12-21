# Security policy

hardware-mcp lets a program drive real instruments, so a flaw here can reach hardware. Reports are
welcome.

## Supported versions

The project is in alpha. Only the latest release receives fixes.

## Reporting a vulnerability

Please report privately, not in a public issue:

1. Open the repository's **Security** tab and choose **Report a vulnerability**
   (GitHub's private vulnerability reporting).
2. Describe what an attacker can do, the version or commit, and the steps to reproduce. A session
   transcript (`serve --record`) helps when an instrument is involved.

If that form is not available, open an issue that says only that you have a security report and
asks for a private contact. Do not include details there.

## What counts

- Getting past the safety policy: a command that runs although the policy, a device rule or a limit
  forbids it, or a confirmation that is applied to something other than what was shown.
- Reaching the daemon from a web page or another machine without the token.
- Connecting to an address the operator did not allow.
- A device, a discovery reply or a driver descriptor that makes the server crash, hang, exhaust
  memory or write outside its data directory.
- Instrument-controlled text that is presented to the model or the operator as if it came from
  the server.

Out of scope: what an operator can do with their own configuration, and plugins the operator
chose to install; a plugin is a program that runs with the operator's rights.

## Checking a download

Each release archive has a `.sha256` file and, from the first release after 0.1.0-alpha.4, a build
attestation:

```sh
gh attestation verify hardware-mcp-<version>-<target>.tar.gz --repo prototypeforge/hardware-mcp
```
