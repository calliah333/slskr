# slskr

slskr is a self-hosted [Soulseek](https://www.slsknet.org) daemon client. It is a single binary with the UI built in, written in Rust.

**This is intended to be deployed on a server.**

![Overview page: live speeds and queue, 30-day upload history](docs/screenshots/overview.png)

<table>
  <tr>
    <td><img src="docs/screenshots/uploads.png" alt="Uploads grouped by user and folder"></td>
    <td><img src="docs/screenshots/settings.png" alt="Settings page with the Soulseek account section"></td>
  </tr>
</table>

These screenshots are anonymized.

## Performance

Numbers from my personal instance (i7-8700K, NixOS) sharing 29,978 files (0.57 TiB). Over
44 hours from 2026-12-20 to 2026-12-21, version 0.5.0 finished 18,454 uploads (418 GiB):

| | |
|---|---|
| CPU | 3.3% of one core on average |
| Memory (RSS) | 102 MiB at peak |

The same machine, with a copy of that instance's 804k transfers:

| | |
|---|---|
| All-time Overview reports | 1–180 ms each, about 230 ms for the page |
| Binary with the UI embedded | 30 MB |
| Web UI (WASM) | 3.8 MB, 1.4 MB gzipped |

What changed in 0.6.0, measured before and after:

| | 0.5.0 | 0.6.0 |
|---|---|---|
| 10 uploads sharing a 20 MiB/s limit, over loopback | 9 cores | 5% of one core |
| Uploads page with 20 uploads running (Chromium, no GPU) | 50% of one core | 7% of one core |
| Peak memory, listing all 771k uploads through the API (517 MB) | 1,001 MiB | 102 MiB |
| Time another request takes meanwhile | 1.1 s | 11 ms |

## Quick start

### Docker Compose

```sh
docker compose up -d
docker compose logs slskr   # shows the setup code
```

Open <http://localhost:5031/setup> and complete [first-run setup](#first-run) with the
setup code from the log. Settings, databases and downloads live in the `slskr-data` volume
(`/data`). To share music, uncomment the bind mount in
[`docker-compose.yml`](docker-compose.yml) and add `/music` to the shares. Forward port
50300 on your router so other users can connect to you.

### Nix

```sh
nix run . -- --data-dir ~/.local/share/slskr
```

`nix build .#slskr` puts the same single binary in `result/bin/slskr`. On the first start
it prints the setup URL at `127.0.0.1:5031`. See [First run](#first-run).

## First run

A fresh install has no web password. The daemon prints a one-time setup code and the setup URL
(`http://<web.listen><web.url_base>/setup`) to its log and stderr. Open the URL, choose the web username and password, and
optionally enter your Soulseek account and the directories to share. From the daemon's own machine no code is needed. If you don't have a Soulseek account yet, create one with the official client from [slsknet.org](https://www.slsknet.org) first.

Setting `web.password` in `slskr.toml` or `SLSKR_WEB_PASSWORD` skips setup; so does
`web.auth = false`. See [docs/API.md](docs/API.md#first-run-setup) for the details.

## Configuration

Most settings are changed in the web UI (Settings: the gear button at the top right).
Things you want to keep in a file or set before the first start (web credentials, the
listen address, the URL base behind a reverse proxy) go in `slskr.toml` in the data directory
or in `SLSKR_<SECTION>_<KEY>` environment variables; anything set there is locked in the UI.
Start from [`slskr.example.toml`](slskr.example.toml); [docs/CONFIGURATION.md](docs/CONFIGURATION.md)
lists every key.

```toml
[web]
username = "admin"
password = "a password for the web UI"
```

## API

Everything the UI does goes through a JSON API under `/api`, with live updates on one
WebSocket. Create an API key in the UI to script it; [docs/API.md](docs/API.md) lists
every route.

## License

slskr was based on [slskd](https://github.com/slskd/slskd) and
[Soulseek.NET](https://github.com/jpdillingham/Soulseek.NET) and has since been completely rewritten. It is
not affiliated with either project and is not compatible with their APIs. AGPL-3.0-or-later; see [LICENSE](LICENSE).
