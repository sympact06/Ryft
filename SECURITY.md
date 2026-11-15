# Security policy

Ryft handles Git credentials, GitHub tokens and SSH key passphrases, and it installs its own updates, so security reports are taken seriously.

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: open the [Security tab](https://github.com/sympact06/Ryft/security) and choose **Report a vulnerability**. Please don't open a public issue for a security problem.

Include the Ryft version, your operating system and the steps to reproduce. Once a fix is released, the advisory is published with credit to you unless you'd rather stay anonymous.

## Supported versions

Only the latest release receives security fixes.

## In scope

- Token, password and passphrase handling: the keychain store, the askpass prompts and how credentials reach `git`.
- The GitHub integration, including the OAuth device flow.
- The updater: release lookup, download verification and installation.
