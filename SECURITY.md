# Security policy

## Supported versions

Security fixes are applied to the latest tagged release and to `main`.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Use GitHub's private
vulnerability reporting: open the repository's **Security** tab and choose
**Report a vulnerability**.

Include:

- the version or commit you tested;
- the smallest reproducible case;
- what an attacker gains (for example: a command escaping its workspace, a path the
  file tools should have refused, an unauthenticated request to the admin port);
- your environment (OS, Rust, Node, and whether the deployment uses the sandbox or
  full-access mode).

You can expect an acknowledgement within a few days, an assessment, and credit in the
fix once it ships (unless you prefer otherwise). This is a volunteer project, so
timelines are best-effort.

## Scope

The harness executes model-generated commands and file operations. Interesting
boundaries include:

- the sandbox (`harness-sandbox`, `harness-sandbox-exec`) and the empty-home,
  path-policy, Landlock, and namespace rules;
- the per-workspace container socket and the mutual-TLS admin port;
- the TLS pair, client certificates, and the CA handling in `handyman-cert`;
- path handling in the file tools, archives, mounts, and volume binds;
- secret handling: provider API keys, registry credentials, and workspace environment
  variables are meant to stay as `${ENV_VAR}` references.

## Safe harbour

Good-faith research on your own deployment is welcome. Do not test against deployments
you do not own or have permission to test, and do not access other people's data.
