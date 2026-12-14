# Deploy the relay on Coolify

[`docker-compose.yml`](docker-compose.yml) runs the relay and MongoDB (a
single-node replica set on a volume). Coolify gives the relay a domain with
TLS and generates the token every device must present.

## 1. Create the resource

Either way works; pick one.

**Paste it.** In a Coolify project choose **+ New → Docker Compose Empty**,
paste the contents of `docker-compose.yml`, and **Save**.

**From the repository.** Choose **+ New → Public Repository** (or your GitHub
App for a private fork), enter this repository, set **Build Pack** to
*Docker Compose*, **Base Directory** to `/` and **Docker Compose Location** to
`/deploy/coolify/docker-compose.yml`. Coolify then picks up changes to the
file on redeploy.

## 2. Check the domain, then deploy

Coolify assigns the `relay` service a generated domain routed to port 8787.
Replace it under the relay's **Domains** with your own if you like, keeping
the `:8787` suffix (for example `https://relay.example.com:8787`). Then
**Deploy**. Both services should turn healthy within a minute.

## 3. Connect

Open **Environment Variables** and copy `SERVICE_PASSWORD_64_RELAYTOKEN`.
That is the relay token. The relay address is the domain with `wss://` and
`/ws`:

```sh
# on the machine with your codebases
pi --rc --rc-relay wss://relay.example.com/ws --rc-token <token>

# on your laptop: Pi Desktop asks for the same address and token, or
pdctl --relay wss://relay.example.com/ws --token <token> pair <code>
```

## Image and updates

The compose pulls `ghcr.io/sleek-inc/pi-relay:edge`, built from `main` on
every push. Set `PI_RELAY_TAG` under **Environment Variables** to pin a
release tag such as `v0.2.0` once releases exist, then redeploy. Pairings,
device records and session history live in the `pi-relay-mongo` volume and
survive redeploys.

## Notes

* MongoDB has no published port and no password: only the relay can reach
  it, on the stack's own network. Don't add `ports:` to it.
* Everything between hosts and clients is sealed end to end; the relay and
  its database only ever hold ciphertext.
* This is self-hosted mode with a shared token. For accounts and sign-in, see
  "Hosted relay" in the main README.
