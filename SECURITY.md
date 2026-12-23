# Security

Please report security problems privately, not in a public issue: write to contact@ndcompany.in with "sysview security" in the subject. Say which version and system you use, what happens, and how to reproduce it.

Examples: reaching the dashboard or its settings without the token, `serve --public` showing more than the README says, or `sysview update` accepting a file it should refuse.

Fixes go into the next release, so please check that the problem is still there in the [latest version](https://github.com/OCEANOFANYTHING/sysview/releases/latest) first.

Every program file is built by GitHub Actions from the tagged source. In releases after v0.5.1, to check that a file you downloaded came from there:

```shell
gh attestation verify <file> --repo OCEANOFANYTHING/sysview
```
