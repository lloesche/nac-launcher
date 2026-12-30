# Release Signing Key Setup

Tagged releases publish a signed `update.toml` manifest (mirrored unchanged to
`https://nacapps.opensourcery.eu/update.toml`, fetched with zero redirects) that cars verify with a
compiled-in Ed25519 public key before downloading or unpacking anything.

Only the repository owner creates and handles the private signing key. Tests use a throwaway key.

## 1. Generate the Ed25519 keypair (owner, offline)

```bash
openssl genpkey -algorithm ED25519 -out release-signing.pem
openssl pkey -in release-signing.pem -pubout -out release-signing.pub.pem
```

Extract the raw 32-byte public key as a Rust byte array:

```bash
openssl pkey -pubin -in release-signing.pub.pem -outform DER \
  | tail -c 32 \
  | od -An -tx1 -v \
  | tr -s ' \n' '\n' \
  | awk 'NF { printf "0x%s, ", $1 } END { print "" }'
```

## 2. Store the private key in GitHub Actions

1. In GitHub repository **Settings → Environments**, create an environment named **`release`**.
2. Under **Deployment branches and tags**, select **Selected branches and tags** and add the tag
   rule **`v*`** only (no `main`, no feature branches, no pull requests).
3. Add an environment secret named **`SIGNING_KEY`** containing the full contents of
   `release-signing.pem`, then delete the local copy (or move it to offline backup storage).
4. Recommended: add a repository tag ruleset restricting `v*` tag creation to the owner.

Only the final `publish` job in `.github/workflows/release.yml` uses `environment: release`, and
that job runs nothing from the repository. It signs the raw `update.toml` payload using the
runner's `openssl`:

```bash
sig=$(openssl pkeyutl -sign -inkey "$KEY_FILE" -rawin -in update-body.toml \
  | xxd -p -c 64)
printf '# ed25519: %s\n' "$sig" | cat - update-body.toml > update.toml
```

## 3. Commit the public key

Paste the 32 bytes from step 1 into `RELEASE_PUBLIC_KEY` in
`crates/nac-launcher/src/update/mod.rs`.

## 4. Rollback protection and limits

The launcher rejects any signed `update.toml` whose `release` version is older than the running
launcher, so replaying an older release's manifest cannot hide newer updates across launcher
releases. What remains is replay of an older manifest from the **same** launcher release version
until a newer launcher release is installed.

## 5. If the private key is ever lost or rotated

A car only trusts the public key compiled into its installed `nac-launcher` binary. If the
private key is lost or must be rotated:

1. Generate a new keypair and replace `SIGNING_KEY` in the `release` environment.
2. Commit the new 32-byte public key to `RELEASE_PUBLIC_KEY` and tag a new release.
3. Update existing cars once using `nac-launcher-install` from a PC; from that version onward,
   on-car updates trust the new key.
