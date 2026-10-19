# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's private
vulnerability reporting: on [github.com/hansihe/kith](https://github.com/hansihe/kith),
open the **Security** tab and choose **Report a vulnerability**
([direct link](https://github.com/hansihe/kith/security/advisories/new)).
Don't open a public issue for it.

Include what is affected (the Android app, the extension, `kith-server`,
`kith-proto`, the `kith` CLI), the version or commit, and how to reproduce
it. You'll get an answer once the report has been read; fixes are
coordinated in the advisory.

## Supported versions

Kith is pre-alpha. Only the latest release and `main` get fixes.

## Scope

Examples of what we want to hear about: a page reaching another app's
server with the phone's identity, a way around pairing, `.alt` traffic
leaving the tunnel (to DNS or a direct connection), a page escaping its
app's window, or the phone's or server's keys leaking.

Bugs in iroh, GeckoView or other dependencies belong with those projects,
but please tell us too if Kith is affected. The security model is
summarised in the [README](README.md#security-model).
