# selfchat GIF relay

The server that searches GIFs for selfchat apps without a key of their
own, so GIFs work out of the box and the GIF service never sees who's
searching. The key for the GIF service stays on the GIF relay, never in
the app. selfchat runs one; anyone can run their own and point their app
at it.

Not built yet: what it will do, and when it's done, is in
[#1](https://github.com/selfchat/gif-relay/issues/1). The app side is
[selfchat/client#217](https://github.com/selfchat/client/issues/217).

## Running your own

It will run in Docker, with the GIF service keys in a `.env` file next to
`docker-compose.yml`, never in the image or the repository:

```sh
cp .env.example .env   # then add your keys
docker compose up -d
```

The other parts of selfchat each have their own repository:
[selfchat/client](https://github.com/selfchat/client) (the app),
[selfchat/proto](https://github.com/selfchat/proto) (the protocol),
[selfchat/server](https://github.com/selfchat/server) (the mailbox server
and the push relay) and
[selfchat/community](https://github.com/selfchat/community) (the
community server).

Licensed under the [AGPL-3.0-or-later](LICENSE).
