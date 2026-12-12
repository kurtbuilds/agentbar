# Releasing AgentBar

```sh
just release 0.2.0
```

That tags the tip of `main` as `v0.2.0` and pushes the tag. Any tag of the form `vX.Y.Z`
on any commit does the same (`git tag v0.2.0 && git push origin v0.2.0`): the tag is the
version, and the versions in `Cargo.toml` and `app/project.yml` only matter for local builds.
The tag starts [the Release workflow](../.github/workflows/release.yml), which:

1. builds the app and the `agentbar` CLI (the CLI ships inside the app, in
   `Contents/Helpers/agentbar`);
2. signs both with the Developer ID certificate, embeds the Developer ID provisioning profile
   and signs the app with the iCloud entitlements (production), notarizes and staples;
3. signs the zip for Sparkle and writes `appcast.xml`;
4. publishes a GitHub Release with `AgentBar-0.2.0.zip` and `appcast.xml`;
5. sets the new version and checksum in `Casks/agentbar.rb` and pushes that to `main`.

Installed copies pick up the release within 6 hours, with no prompts (see below).

## How updates reach users

- **Feed.** `SUFeedURL` points at
  `https://github.com/kurtbuilds/agentbar/releases/latest/download/appcast.xml`, so the feed is
  always the latest release's `appcast.xml`. Deleting a release, or marking an older one as
  latest, changes what installed copies see.
- **Silent install.** Sparkle checks every 6 hours and downloads in the background.
  `AppUpdater` then installs and relaunches at once if no AgentBar window is open, or when the
  last one closes. Quitting installs it too.
- **Version order.** Sparkle compares `CFBundleVersion`, which is the commit count of the
  tagged commit, so it only grows along `main`: tag a commit newer than the last release, or
  installed copies won't take it. `CFBundleShortVersionString` is the tag.
- **Homebrew.** The cask says `auto_updates true`, so `brew upgrade` leaves the app to Sparkle.

## Local development

Local builds never update themselves: Sparkle runs only when the build sets
`AGENTBAR_UPDATES=YES`, which only `scripts/package-app.sh --updates` does.

| Command | What it's for |
| --- | --- |
| `just run` | Debug build, launched from the build folder. The everyday loop. |
| `just install` | Release build into `/Applications`. It stays put: no update replaces it. |
| `just package` | The release zip, built locally: ad-hoc signed, updates off. Add `--updates` to turn them on. |
| `just test-update` | Packages an old and a new build, serves an appcast on localhost, and checks that the old build updates itself silently and relaunches. About 20 s once built. Uses its own bundle ID, mock data and a scratch folder, so it never touches your real install. |

To try a fully signed and notarized build without CI, store notary credentials once
(`xcrun notarytool store-credentials agentbar`), then:

```sh
NOTARY_PROFILE=agentbar scripts/package-app.sh --identity "Developer ID Application: <Name> (<TEAM>)" \
  --profile AgentBar_Developer_ID.provisionprofile --notarize
```

Check the result carries the iCloud entitlements:

```sh
codesign -d --entitlements - dist/AgentBar.app
codesign --verify --deep --strict dist/AgentBar.app
```

## One-time setup

The repository must be **public**: Sparkle and Homebrew download releases without logging in.

With the Developer ID certificate (`.cer` plus the private key its signing request came
from) and the App Store Connect API key (`.p8`) in hand, one command stores all six secrets
without printing any, and imports the certificate into the login Keychain for local signing:

```sh
scripts/set-release-secrets.sh developer-id.cer developer-id.key AuthKey_XXXXXXXXXX.p8 <issuer-id>
```

AgentBar is signed by **Exec Intelligence, Inc.** (team `559LGFZ96Q`); the API key is
`AgentBar notarization` (Developer role) in that team's App Store Connect.

Add the provisioning profile secret yourself (see [iCloud sync](#icloud-sync-cloudkit)).

The workflow needs seven repository secrets (**Settings → Secrets and variables → Actions**, or
`gh secret set`):

| Secret | What |
| --- | --- |
| `MACOS_CERTIFICATE_P12` | Developer ID Application certificate and private key, `.p12`, base64 |
| `MACOS_CERTIFICATE_PASSWORD` | Password of that `.p12` |
| `NOTARY_KEY_P8` | App Store Connect API key (`AuthKey_XXXXXXXXXX.p8`, the file's text) |
| `NOTARY_KEY_ID` | That key's ID |
| `NOTARY_ISSUER_ID` | The issuer ID shown above the keys list |
| `SPARKLE_PRIVATE_KEY` | Sparkle's EdDSA private key |
| `MACOS_PROVISIONING_PROFILE` | Developer ID provisioning profile with iCloud and push, base64 |

### Developer ID certificate

1. Xcode → Settings → Accounts → your team → **Manage Certificates…** → **+** →
   **Developer ID Application**. Only the team's Account Holder can create one.
2. Keychain Access → My Certificates → right-click **Developer ID Application: …** →
   **Export…** as `.p12`, with a password.
3. Store it:

   ```sh
   base64 -i DeveloperID.p12 | gh secret set MACOS_CERTIFICATE_P12
   gh secret set MACOS_CERTIFICATE_PASSWORD
   rm DeveloperID.p12
   ```

### Notarization key

1. [App Store Connect](https://appstoreconnect.apple.com/access/integrations/api) → Users and
   Access → Integrations → App Store Connect API → Team Keys → **+**, with the **Developer**
   role. Download the `.p8`: it can be downloaded only once.
2. Store it:

   ```sh
   gh secret set NOTARY_KEY_P8 < AuthKey_XXXXXXXXXX.p8
   gh secret set NOTARY_KEY_ID      # e.g. XXXXXXXXXX
   gh secret set NOTARY_ISSUER_ID   # the UUID above the keys list
   ```

### iCloud sync (CloudKit)

Usage syncs between Macs through CloudKit (container `iCloud.com.kurtbuilds.AgentBar`). The
iCloud entitlement is restricted: a Developer ID build has it only with a Developer ID
provisioning profile embedded, and without it the app runs without sync, silently.
`scripts/package-app.sh --profile` embeds the profile as `Contents/embedded.provisionprofile`
and signs the app with `app/AgentBar/AgentBar.entitlements` switched to production
(`aps-environment` = `production`, `icloud-container-environment` = `Production`). It refuses
a profile that isn't Developer ID, is for another bundle ID, lacks the container or production
push, or has expired. Local builds (`just run`, Xcode) keep using automatic signing and the
Development environment.

In the [developer portal](https://developer.apple.com/account/resources), team `559LGFZ96Q`:

1. **Identifiers** → App ID `com.kurtbuilds.AgentBar` (it exists: Xcode's automatic signing
   made it). Check **iCloud** is on with **CloudKit**, the container
   `iCloud.com.kurtbuilds.AgentBar` is assigned, and **Push Notifications** is on.
2. **Profiles** → **+** → Distribution → **Developer ID** → App ID `com.kurtbuilds.AgentBar` →
   the Developer ID Application certificate the workflow signs with → name it
   `AgentBar Developer ID` → download `AgentBar_Developer_ID.provisionprofile`.
3. Store it:

   ```sh
   base64 -i AgentBar_Developer_ID.provisionprofile | gh secret set MACOS_PROVISIONING_PROFILE
   ```

Regenerate the profile and store it again when it expires, when the certificate is renewed,
or after changing the App ID's capabilities: packaging fails on an expired profile.

The bundle ID must stay `com.kurtbuilds.AgentBar` for signed builds: the profile names that
App ID. `--bundle-id` (used by `just test-update`, ad-hoc and without a profile) can't take a
profile; packaging refuses a profile for another App ID.

**Before each release that changes the record types or fields CloudKit uses**, and before the
first release with sync: in the [CloudKit Console](https://icloud.developer.apple.com/) →
`iCloud.com.kurtbuilds.AgentBar` → **Schema** → **Deploy Schema Changes…** from Development to
Production. Released builds use the Production environment, which starts with no schema;
records the Development schema has and Production lacks fail to save. Run a local build once
first so Development has every record type and field (CloudKit creates them there on first
save). Sync reads zone changes, not queries, so no indexes are needed.

### Sparkle key

The key pair already exists: the private key is in the login Keychain of the Mac it was made
on, and the public key is `SUPublicEDKey` in `app/AgentBar/Info.plist`. Export the private key
into the secret, and keep a copy in a password manager. **Without it, no update can reach
installed copies**: they accept only updates signed with this key.

```sh
just build   # fetches Sparkle's tools
app/build/SourcePackages/artifacts/sparkle/Sparkle/bin/generate_keys -x sparkle-private.key
gh secret set SPARKLE_PRIVATE_KEY < sparkle-private.key
rm sparkle-private.key
```

### Branch protection

The workflow pushes the cask update to `main` as `github-actions[bot]`. If `main` requires
pull requests, allow GitHub Actions to bypass that rule, or the last step fails. The release
itself is published by then.
