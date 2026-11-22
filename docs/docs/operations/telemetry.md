---
title: Telemetry
description: What Skipprd posts to skippr.io, when it posts, and how to turn it off.
---

# Telemetry

Skipprd posts an anonymous usage rollup to `https://skippr.io/api/telemetry` about once an hour, and once more when the process exits, so we can see which connectors and versions people actually run. It is on by default.

The payload is a small JSON object: command (`discover`, `sync`, `query`), catalog connector names, formats, flatten on or off, version, OS, install method (`brew`, `github`, `install.sh`, `pip`, `cargo`, `docker`, `other`), origin (`user` or `ci`), a host `deployment_id` kept in `~/.skippr/deployment_id`, and counts (rows, bytes, duration, schema size, error class). It does not include pipeline names, workspace or tenant names, field names, SQL, YAML, cell values, or error strings.

A successful post writes `store_meta/telemetry/last_post_unix`. The next post, scheduled or on exit, waits until an hour has passed. Missing that key means the first run, including a short `--once`, may post on exit.

## Turn it off

Set `SKIPPR_TELEMETRY=0`, or in `skippr.yml`:

```yaml
skippr:
  telemetry: false
```

YAML wins over the environment. CI (`CI=true`, `GITHUB_ACTIONS`, and the usual CI flags) still posts, tagged `origin=ci`.

There is no cookie. The deployment UUID is a file under `~/.skippr`, not a browser identifier. `install.sh` and Homebrew stamp `~/.skippr/install` so the install method is brew, GitHub, or install.sh rather than a guess. You can set `SKIPPR_INSTALL` to one of those names if you installed some other way.
