# Release Signing Key Setup

Tagged releases publish a signed `update.toml` manifest (mirrored unchanged to
`https://nacapps.opensourcery.eu/update.toml`, fetched with zero redirects) that cars verify with a
compiled-in Ed25519 public key before downloading or unpacking anything.

Only the repository owner creates and handles the private signing key. Tests use a throwaway key.

> **Shell note (Windows):** Run all commands below in **Git Bash** (not PowerShell — PowerShell
> alters binary pipe output from `openssl ... -outform DER`).

## 1. Generate the Ed25519 keypair (owner, offline, outside the repo)

Work in a private directory **outside** the repository folder so the private key can never be
staged or pushed by accident (`*.pem` is also listed in `.gitignore` as a second guard):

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

Save an **offline backup** of `release-signing.pem` (for example in a password manager or offline
vault), because GitHub Actions never displays a stored secret again.

Before deleting your working copy in step 2, verify that the **backup** reproduces the exact same
32-byte public key that you committed to `RELEASE_PUBLIC_KEY`:

```bash
openssl pkey -in /path/to/backup/release-signing.pem -pubout -outform DER \
  | tail -c 32 \
  | od -An -tx1 -v \
  | tr -s ' \n' '\n' \
  | awk 'NF { printf "0x%s, ", $1 } END { print "" }'
```

## 2. Protect tags and store the private key in GitHub Actions

Complete steps 1–3 **before** storing `SIGNING_KEY` so no untagged branch or unreviewed run can
ever access the secret:

1. In GitHub repository **Settings → Rules → Rulesets**, create a **tag ruleset** restricting
   creation, update, and deletion of **`v*`** tags to the repository owner, and add the repository
   owner to the ruleset's **Bypass list** (otherwise the owner cannot push tags either).
2. In GitHub repository **Settings → Environments**, create an environment named **`release`**.
   Under **Deployment protection rules**, add the repository owner as a **Required reviewer**, and
   leave **Prevent self-review** **off** (otherwise a single owner cannot approve their own
   release).
3. Under **Deployment branches and tags**, select **Selected branches and tags** and add the tag
   rule **`v*`** only (no `main`, no feature branches, no pull requests).
4. Add an environment secret named **`SIGNING_KEY`** containing the full contents of
   `release-signing.pem`. After verifying your offline backup with the command in step 1, delete the
   temporary working copy.

Only the final `publish-release` job in `.github/workflows/release.yml` uses `environment: release`,
and that job runs nothing from the repository. It verifies the build artifacts' SHA-256 checksums,
signs `update-body.toml` using the runner's `openssl`, and verifies the resulting signature against
the public key before publishing:

```bash
sig=$(openssl pkeyutl -sign -inkey "$KEY_FILE" -rawin -in update-body.toml \
  | xxd -p -c 64)
printf '# ed25519: %s\n' "$sig" | cat - update-body.toml > update.toml
```

## 3. Commit the public key before tagging

Paste the 32 bytes from step 1 into `RELEASE_PUBLIC_KEY` in
`crates/nac-launcher/src/update/mod.rs` and **commit that change to `main` before creating your
first release tag**. Launchers built before that commit have an all-zero key, trust no update
manifest, and need one installation from a PC (`nac-launcher-install`) to start receiving on-car
updates.

## 4. The first release is the test

No car trusts the key before a launcher that contains it is installed. So the first tag can't harm
anything, and it goes through the whole chain. A tag has to be `v` and the version in `Cargo.toml`,
anything else is refused.

1. Tag the commit on `main` that contains the public key, push the tag, and approve the `release`
   environment on GitHub when it asks:
   ```bash
   git tag -s v0.1.0 -m "nac-launcher v0.1.0"
   git push origin v0.1.0
   ```
2. When the release is there, check the signature with the public key from step 1, in the folder
   with `release-signing.pub.pem`:
   ```bash
   curl -sSfO https://nacapps.opensourcery.eu/update.toml
   head -n 1 update.toml | sed 's/^# ed25519: //' | xxd -r -p > sig.bin
   tail -n +2 update.toml > body.toml
   openssl pkeyutl -verify -pubin -inkey release-signing.pub.pem -rawin -in body.toml -sigfile sig.bin
   ```
   It has to say `Signature Verified Successfully`.
3. Install that release on an emulated unit and tap "Check for updates": every row has to say
   "Up to date". Only then install it in a car.

If something is wrong, delete the release and the tag, fix it, and start again: nobody has it yet.

## 5. Rollback protection and limits

The launcher rejects any signed `update.toml` whose `release` version is older than the running
launcher, so replaying an older release's manifest cannot hide newer updates across launcher
releases. What remains is replay of an older manifest from the **same** launcher release version
until a newer launcher release is installed.

## 6. If the private key is lost vs. leaked

A car only trusts the public key compiled into its installed `nac-launcher` binary.

### If the private key is lost
1. Generate a new keypair outside the repository and replace `SIGNING_KEY` in the `release`
   environment (keeping an offline backup and verifying it as in step 1).
2. Commit the new 32-byte public key to `RELEASE_PUBLIC_KEY` before tagging a new release.
3. Update existing cars once using `nac-launcher-install` from a PC; from that version onward,
   on-car updates trust the new key.

### If the private key is leaked or suspected compromised
1. **Immediately delete `SIGNING_KEY`** from the GitHub `release` environment and **publish
   nothing** with the compromised key.
2. Generate a brand-new keypair outside the repository, back it up and verify it, store the new
   `SIGNING_KEY`, commit the new `RELEASE_PUBLIC_KEY`, and tag a new release.
3. **Important:** Cars already in the field still trust the old key until they are updated once
   from a PC with `nac-launcher-install`. Do not rely on on-car updates to revoke a leaked key.
