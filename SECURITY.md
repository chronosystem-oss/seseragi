# Security policy

## Supported versions

seseragi is pre-release. Until 1.0, only the latest release receives security fixes.

| Version | Supported |
|---|---|
| 0.1.x (latest) | Yes |
| Older | No |

## Reporting a vulnerability

Please do not open a public issue for security problems.

Report it through GitHub private vulnerability reporting instead: on the
[repository](https://github.com/chronosystem-oss/seseragi), open the Security tab and choose
"Report a vulnerability". The report is visible only to you and the maintainers.

Include what you can of: the affected version or commit, the configuration involved, a sample
file or request that reproduces the problem, and the impact you expect. We aim to acknowledge
reports within 5 working days and to agree on a disclosure date with you; credit is given unless
you prefer not.

## Scope and design assumptions

- seseragi reads only the MP4 files named in its configuration. A malformed file must not crash
  the server or the loading of other videos; it is rejected with a logged reason. The loading
  path is fuzzed (`fuzz/`)
- URL parts are matched only against configured names; they never become filesystem paths
- `#![forbid(unsafe_code)]`; dependencies are checked with `cargo deny` (licences and RustSec)
- TLS, rate limits and connection limits are expected from a reverse proxy in front of seseragi

In scope: the seseragi binary and its handling of configuration, MP4 input and HTTP requests.
Out of scope: problems that need write access to the configuration or the media files, and bugs
in players or reverse proxies (report those upstream).
