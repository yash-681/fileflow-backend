# FilePorter production release sign-off

**Release:** FilePorter 0.1.0 · backend contract 0.7.0
**Branches:** fileporter-backend `production` · fileporter-frontend `production`
**Prepared:** 13 December 2026

Each item needs the named role's approval before the installers are
published. Items already checked were verified by the engineering run
recorded in `e2e/report` (see "Evidence").

## Engineering (verified)
- [x] Developer-only features removed (top bar Mode/Platform switch, screen notes, fake window frame, browser prototype with mock data, unfinished Insights screens, developer Settings card, placeholder shell).
- [x] Test-only overrides (data folder, Trash folder, key file) compiled out of release builds; test hooks only with `--features e2e`.
- [x] Backend: format, lint and the full test suite pass on macOS, Windows and Linux CI.
- [x] Frontend: type check, unit tests and production build pass.
- [x] End-to-end click-through of the release build on macOS and Windows (report attached).
- [x] Installers build for macOS (.app, .dmg) and Windows (.msi, setup .exe).

## Required before publishing (open)
| # | Item | Owner | Status |
|---|---|---|---|
| 1 | macOS Developer ID certificate, signing and notarization | Release manager | ☐ |
| 2 | Windows code-signing certificate (EV recommended) | Release manager | ☐ |
| 3 | EULA approved by legal (`docs/legal/EULA.md`) and added to the installers | Legal | ☐ |
| 4 | Privacy notice approved and published (`docs/legal/PRIVACY.md`) | Legal / DPO | ☐ |
| 5 | Open-source licence notices compiled for the bundled dependencies | Legal / Engineering | ☐ |
| 6 | Release tag matches the app and workspace version | Product | ☐ |
| 7 | Manual check on a clean Windows 10/11 and macOS 11+ machine with the signed installers | QA | ☐ |
| 8 | Two-computer sharing check over real Wi-Fi (CI tests two instances on one machine) | QA | ☐ |
| 9 | Support contact and update policy decided | Product | ☐ |

## macOS signing and notarization setup

The existing ad-hoc signature is not an Apple Developer ID signature. To
publish outside the App Store without the unidentified-developer warning, the
release manager must:

1. Use a paid Apple Developer Program account and create a **Developer ID
   Application** certificate. Install it with its private key in Keychain.
   Export the certificate and private key together as a password-protected
   `.p12` file. Do not commit the file or send credentials in chat.
2. In the **upstream backend repository**, an administrator must configure
   these GitHub Actions secrets:
   - `APPLE_CERTIFICATE`: base64-encoded contents of the `.p12`.
   - `APPLE_CERTIFICATE_PASSWORD`: the `.p12` export password.
   - `APPLE_SIGNING_IDENTITY`: the full `Developer ID Application: …`
     identity shown by `security find-identity -v -p codesigning`.
   - `APPLE_ID`: the Apple Account email used for notarization.
   - `APPLE_PASSWORD`: an Apple **app-specific password**, not the account password.
   - `APPLE_TEAM_ID`: the Apple Developer team ID for the certificate.
3. Keep the existing `TAURI_SIGNING_PRIVATE_KEY` and
   `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` secrets: these sign updater packages
   and do not replace Apple's Developer ID signature.
4. Merge this release workflow into the production branch, then publish a new
   version tag. The macOS release job fails if credentials are missing or if
   signature, team, stapled ticket or Gatekeeper verification fails. Non-tag
   macOS builds remain ad-hoc signed for development.
5. Test the downloaded DMG on a clean Mac. The already-published v0.2.2 cannot
   acquire a Developer ID signature without rebuilding and publishing a new
   installer.

See [Tauri's macOS signing guide](https://v2.tauri.app/distribute/sign/macos/)
and [GitHub's Actions secrets guide](https://docs.github.com/en/actions/security-for-github-actions/security-guides/using-secrets-in-github-actions).

## Approvals
| Role | Name | Decision | Date |
|---|---|---|---|
| Engineering lead | | ☐ Approve ☐ Reject | |
| QA lead | | ☐ Approve ☐ Reject | |
| Product owner | | ☐ Approve ☐ Reject | |
| Legal | | ☐ Approve ☐ Reject | |
| Security | | ☐ Approve ☐ Reject | |

## Evidence
- End-to-end report: `e2e-report-2026-12-13.html` (macOS and Windows runs, screenshots)
- CI: `.github/workflows/ci.yml` (tests) and `.github/workflows/release.yml` (installers + end-to-end)
- Production build notes: `docs/production.md`
