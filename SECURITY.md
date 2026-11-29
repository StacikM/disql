# Security

## Reporting a problem

If you find a security problem in DisQL (for example a way to read or change data without permission, get around
API keys, or run SQL through the HTTP API or slash commands that shouldn't be allowed), please **don't open a public
issue**. Instead, report it privately through GitHub:
**[Report a vulnerability](https://github.com/StacikM/disql/security/advisories/new)**.

Please include what you did, what happened, and which version (`disql --version`). You'll get an answer as soon as
possible, and a fix will be released before the problem is made public.

## Supported versions

Only the newest release gets security fixes. Update with `disql update`.

## Keeping your database safe

- **Keep `disql.toml` private.** It holds your bot token, the Postgres password and (if you use it) the encryption key.
  Never upload it or paste it anywhere. If it leaks, reset the bot token in the Discord Developer Portal.
- **Leave `private = true`** under `[access]`, and only give server admin to people you trust: Discord doesn't let
  bots hide channels from admins.
- **Don't open the HTTP API or Postgres server to the internet without protection.** Keep them on `127.0.0.1`, or put
  the HTTP API behind HTTPS and set a Postgres password.
- **Don't store sensitive data** (passwords, payment details, health records) in DisQL. Discord's developer policy
  doesn't allow it, and data on Discord is only as safe as your server.
