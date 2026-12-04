# selfchat GIF relay

The server that searches GIFs for selfchat apps without a key of their
own, so GIFs work out of the box and the GIF service never sees who's
searching. The key for the GIF service stays on the GIF relay, never in
the app. selfchat runs one; anyone can run their own and point their app
at it. Like all of selfchat, it's free and open source.

The app reaches it the way it reaches a mailbox server: by its address,
over an encrypted connection, with no domain, certificate or open web
port. It answers GIF searches only.

## What it sees

- **The GIF service** (KLIPY or GIPHY) sees the GIF relay's address and
  one id for all of its searches: never who's searching.
- **The GIF relay** sees what's searched and which account asked (each
  request carries the device's certificate), and the device's address
  when it connects directly. It keeps none of it: it counts searches per
  account and per address for an hour, in memory, so one person can't use
  up the GIF service's limit for everyone, and logs only totals ("searches,
  GIFs, refused in the last hour").
- Over the limit, the app is told "Too many GIF searches. Try again in N
  minutes."
- Trending GIFs and the GIFs people fetch are kept in memory for a while,
  so popular ones aren't fetched from the GIF service again for everyone.

## Running your own

You need a key from a GIF service: a KLIPY app key
(https://partner.klipy.com), a GIPHY API key
(https://developers.giphy.com), or both. It runs in Docker, with the keys
in a `.env` file next to `docker-compose.yml`, never in the image or the
repository:

```sh
cd deploy
cp .env.example .env        # then put your key in .env
docker compose up -d
docker compose exec gif-relay selfchat-gif-relay address
```

The last line prints the GIF relay's address. In the app, paste it in
Settings › Media › GIFs › Your own GIF relay. The address comes from the
key the GIF relay keeps in its data volume: keep the volume to keep the
address.

Open the UDP port in `SELFCHAT_PORT` (7481 in the example) in your
firewall, so devices connect directly. Through a relay a device's address
is hidden, and then only the limit per account applies. All the settings
are in [`deploy/.env.example`](deploy/.env.example); `selfchat-gif-relay
run --help` explains each one. The keys can also come from files
(`SELFCHAT_KLIPY_KEY_FILE`, `SELFCHAT_GIPHY_KEY_FILE`), such as Docker
secrets.

Without Docker: `cargo run --release -p selfchat-gif-relay -- run`, with
the same settings in the environment.

## In this repository

- `crates/selfchat-gifs`: GIF search itself, the one copy the GIF relay,
  the mailbox server (selfchat/mailbox-server) and the app all use.
- `crates/selfchat-gif-relay`: the GIF relay.
- `deploy`: the Docker image, `docker-compose.yml` and `.env.example`.

Releases: a `vX.Y.Z` tag publishes the image
`ghcr.io/selfchat/gif-relay`. The mailbox server and the app pin
`selfchat-gifs` by that tag, on the same `selfchat-proto` tag as
everything else (see CONTRIBUTING.md).

## Contributing

Issues and pull requests are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md):
how we pick up work, branch, write and release. Found a security problem?
Please don't open an issue: report it privately from the
[Security tab](https://github.com/selfchat/gif-relay/security).

## selfchat's repositories

| Repository | What's in it |
| --- | --- |
| [client](https://github.com/selfchat/client) | The app, for Windows, macOS and Linux |
| [proto](https://github.com/selfchat/proto) | The protocol, shared by the app and every server |
| [mailbox-server](https://github.com/selfchat/mailbox-server) | The mailbox server, which holds your messages while you're offline, and the push relay |
| [community-server](https://github.com/selfchat/community-server) | The community server |
| [gif-relay](https://github.com/selfchat/gif-relay) | The GIF relay (you are here) |
| [website](https://github.com/selfchat/website) | The landing page and guides |
| [client-releases](https://github.com/selfchat/client-releases), [mailbox-server-releases](https://github.com/selfchat/mailbox-server-releases), [community-server-releases](https://github.com/selfchat/community-server-releases) | Downloads, built from the source by GitHub Actions |

## Licence

The GIF relay is free software under the [GNU Affero General Public
License v3.0 or later](LICENSE). If you run a changed version for other
people to use, you have to publish your changes under the same licence.
