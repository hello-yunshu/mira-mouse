// SPDX-License-Identifier: AGPL-3.0-or-later
// 1.2.22 is source-only. Keep both READMEs linked to the published installers
// until the next release bump, without changing the build or updater version.
export function downloadVersion(sourceVersion) {
  return sourceVersion === '1.2.22' ? '1.2.21' : sourceVersion;
}
