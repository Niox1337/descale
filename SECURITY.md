# Security policy

## Supported versions

Only the latest released version of descale receives security fixes.

## Report a vulnerability

Please do not open a public issue for a security problem.

Use GitHub's private reporting instead. Open the [Security tab](https://github.com/Niox1337/descale/security/advisories/new) of the repository and choose "Report a vulnerability". Include the descale version, your operating system and file system, and the steps to reproduce.

You can expect a first reply within a week. Once a fix is available the report is published together with credit to the reporter, unless you prefer to stay anonymous.

## What counts

descale reads build directories and can delete or clone files inside them, so these reports are especially welcome.

- A command that removes or overwrites files outside the build directories it is meant to manage.
- A path handling flaw such as a symbolic link or path traversal problem that leads to the above.
- A way to make `descale trim --fix` leave a manifest or `Cargo.lock` damaged without rollback.
