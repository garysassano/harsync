# Security

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: open the repository's [Security tab](https://github.com/garysassano/harsync/security) and choose **Report a vulnerability**. Please do not open a public issue or pull request for them.

Include what you can of:

- the harsync version (`harsync --version`) and operating system;
- the harness or subsystem involved (`skills`, `instructions`, `mcp`, `bundles` and so on);
- what an attacker can do, and the steps or a proof of concept that shows it.

Leave out real secrets: tokens, headers, API keys and environment values in logs or configs should be redacted or revoked first.

## Supported versions

While harsync is at `0.x`, only the latest release gets security fixes. Fixes ship in a new release; upgrade rather than expecting backports.
