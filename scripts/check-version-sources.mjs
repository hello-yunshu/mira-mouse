#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-or-later
import { readFileSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { inflateRawSync } from 'node:zlib';

function readZipEntry(path, entryName) {
  const data = readFileSync(path);
  let eocd = -1;
  for (let index = data.length - 22; index >= Math.max(0, data.length - 22 - 65535); index -= 1) {
    if (data.readUInt32LE(index) === 0x06054b50) {
      eocd = index;
      break;
    }
  }
  if (eocd < 0) throw new Error(`${path} is not a ZIP archive`);
  const count = data.readUInt16LE(eocd + 10);
  let offset = data.readUInt32LE(eocd + 16);
  for (let index = 0; index < count; index += 1) {
    if (data.readUInt32LE(offset) !== 0x02014b50) throw new Error(`${path} has an invalid ZIP directory`);
    const method = data.readUInt16LE(offset + 10);
    const compressedSize = data.readUInt32LE(offset + 20);
    const nameLength = data.readUInt16LE(offset + 28);
    const extraLength = data.readUInt16LE(offset + 30);
    const commentLength = data.readUInt16LE(offset + 32);
    const localOffset = data.readUInt32LE(offset + 42);
    const name = data.toString('utf8', offset + 46, offset + 46 + nameLength);
    if (name === entryName) {
      if (data.readUInt32LE(localOffset) !== 0x04034b50) throw new Error(`${path} has an invalid ZIP header`);
      const localNameLength = data.readUInt16LE(localOffset + 26);
      const localExtraLength = data.readUInt16LE(localOffset + 28);
      const start = localOffset + 30 + localNameLength + localExtraLength;
      const compressed = data.subarray(start, start + compressedSize);
      if (method === 0) return compressed;
      if (method === 8) return inflateRawSync(compressed);
      throw new Error(`${path} uses unsupported ZIP compression method ${method}`);
    }
    offset += 46 + nameLength + extraLength + commentLength;
  }
  throw new Error(`${path} is missing ${entryName}`);
}

function assertNoOwnVersion(name, object) {
  if (Object.hasOwn(object, 'version')) {
    throw new Error(`${name} must not define the app version; edit Cargo.toml [workspace.package].version only`);
  }
}

function workspacePackageBlock(cargoToml) {
  const match = cargoToml.match(/\[workspace\.package\]([\s\S]*?)(?:\n\[|$)/);
  if (!match) throw new Error('Cargo.toml is missing [workspace.package]');
  return match[1];
}

function workspaceMembers(cargoToml) {
  const match = cargoToml.match(/members\s*=\s*\[([\s\S]*?)\]/);
  if (!match) throw new Error('Cargo.toml is missing workspace members');
  return [...match[1].matchAll(/"([^"]+)"/g)].map((member) => member[1]);
}

const semver = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;
const cargoToml = await readFile('Cargo.toml', 'utf8');
const appVersion = workspacePackageBlock(cargoToml).match(/^\s*version\s*=\s*"([^"]+)"/m)?.[1];
if (!appVersion || !semver.test(appVersion)) {
  throw new Error('Cargo.toml [workspace.package].version must be SemVer');
}

assertNoOwnVersion('package.json', JSON.parse(await readFile('package.json', 'utf8')));

const lock = JSON.parse(await readFile('package-lock.json', 'utf8'));
assertNoOwnVersion('package-lock.json packages[""]', lock.packages?.[''] ?? {});

const tauriConfig = JSON.parse(await readFile('src-tauri/tauri.conf.json', 'utf8'));
assertNoOwnVersion('src-tauri/tauri.conf.json', tauriConfig);

for (const member of workspaceMembers(cargoToml)) {
  const manifest = await readFile(`${member}/Cargo.toml`, 'utf8');
  if (member === 'crates/mira-plugin-cli') {
    const cliVersion = manifest.match(/^\s*version\s*=\s*"([^"]+)"\s*$/m)?.[1];
    if (!cliVersion || !semver.test(cliVersion)) {
      throw new Error(
        'crates/mira-plugin-cli/Cargo.toml must define its independent SemVer release version',
      );
    }
    continue;
  }
  if (!/^\s*version\.workspace\s*=\s*true\s*$/m.test(manifest)) {
    throw new Error(`${member}/Cargo.toml must use version.workspace = true`);
  }
}

const appVersionScript = await readFile('scripts/app-version.mjs', 'utf8');
if (!appVersionScript.includes("readFile('Cargo.toml'") && !appVersionScript.includes('readFile("Cargo.toml"')) {
  throw new Error('scripts/app-version.mjs must read the app version from Cargo.toml');
}

const workflow = await readFile('.github/workflows/pipeline.yml', 'utf8');
if (!workflow.includes('current_version=$(node scripts/app-version.mjs)')) {
  throw new Error('.github/workflows/pipeline.yml must derive release version via scripts/app-version.mjs');
}
if (/package\.json['"]?\)\.version|package\.json['"]?\]\.version/.test(workflow)) {
  throw new Error('.github/workflows/pipeline.yml must not read the app version from package.json');
}

const cliReleaseWorkflow = await readFile('.github/workflows/mira-plugin-cli-release.yml', 'utf8');
if (/\bmacos-13\b/.test(cliReleaseWorkflow)) {
  throw new Error('.github/workflows/mira-plugin-cli-release.yml must not use the retired macos-13 runner');
}
if (
  !cliReleaseWorkflow.includes('runner: macos-15') ||
  !cliReleaseWorkflow.includes('runner: macos-15-intel')
) {
  throw new Error(
    '.github/workflows/mira-plugin-cli-release.yml must build both Apple Silicon and Intel macOS targets',
  );
}
if (!cliReleaseWorkflow.includes('sudo apt-get install -y libudev-dev')) {
  throw new Error(
    '.github/workflows/mira-plugin-cli-release.yml must install the Linux hidapi build dependency',
  );
}
if (!cliReleaseWorkflow.includes('shasum -a 256')) {
  throw new Error(
    '.github/workflows/mira-plugin-cli-release.yml must support SHA-256 generation on macOS',
  );
}

const modelPackWorkflow = await readFile('.github/workflows/model-pack.yml', 'utf8');
const previewWorkflow = await readFile('.github/workflows/preview.yml', 'utf8');
const handlerReleaseWorkflow = await readFile(
  '.github/workflows/local-ai-handler-release.yml',
  'utf8',
);
const runtimeSyncWorkflow = await readFile('.github/workflows/sync-rill-runtime.yml', 'utf8');
const rillWorkflows = [
  workflow,
  previewWorkflow,
  modelPackWorkflow,
  handlerReleaseWorkflow,
  runtimeSyncWorkflow,
].join('\n');
if (/repository:\s*hello-yunshu\/rill-ml[\s\S]{0,120}?ref:\s*v\d+\.\d+\.\d+/.test(rillWorkflows)) {
  throw new Error('Rill workflow checkouts must use a verified resolver output, not a fixed tag');
}
if (!workflow.includes('resolve-latest-rill-release.mjs')) {
  throw new Error('.github/workflows/pipeline.yml must resolve the latest signed Rill release');
}
const xtask = await readFile('xtask/src/main.rs', 'utf8');
if (!xtask.includes('/releases/download/local-ai-stable/stable-index.json')) {
  throw new Error('xtask dist-sidecar must default to the promoted local-ai-stable index');
}
if (xtask.includes('/releases/latest/download/stable-index.json')) {
  throw new Error('xtask dist-sidecar must not use the GitHub latest Release as Stable');
}
for (const forbidden of [
  'macos-15-intel',
  'universal-apple-darwin',
  'x86_64-apple-darwin',
  'darwin-x86_64',
  '_universal.dmg',
]) {
  if (rillWorkflows.includes(forbidden)) {
    throw new Error(`Mira macOS releases are ARM64-only; remove ${forbidden}`);
  }
}
if (/\bmapfile\b/.test(runtimeSyncWorkflow) || /\bmapfile\b/.test(handlerReleaseWorkflow)) {
  throw new Error('Local AI workflows must remain compatible with the macOS system Bash');
}
for (const script of [
  'scripts/resolve-latest-rill-release.mjs',
  'scripts/build-local-ai-release-index.mjs',
  'scripts/build-rill-runtime-release-index.mjs',
  'scripts/inspect-mira-local-ai-index.mjs',
]) {
  const source = await readFile(script, 'utf8');
  if (source.includes("['macos', 'x86_64']")) {
    throw new Error(`${script} must not publish or require an Intel macOS Runtime`);
  }
}
if (xtask.includes('"x86_64-apple-darwin" =>')) {
  throw new Error('xtask must reject Intel macOS sidecar downloads');
}

// App 元数据仍由 scripts/sync-version.mjs 同步；本地 AI 模型和 handler
// 使用独立版本，只校验各自来源内部一致性。
function assertSynced(label, text, pattern, expected) {
  const match = text.match(pattern);
  if (!match) {
    throw new Error(`${label}: could not find version field; run \`npm run sync:version\``);
  }
  if (match[1] !== expected) {
    throw new Error(
      `${label} version is ${match[1]} but expected ${expected}; run \`npm run sync:version\``,
    );
  }
}

const handlerCargo = await readFile('handlers/mira-battery-handler/Cargo.toml', 'utf8');
const handlerVersion = handlerCargo.match(/^\[package\][\s\S]*?version\s*=\s*"([^"]+)"/m)?.[1];
const handlerManifest = JSON.parse(
  await readFile('handlers/mira-battery-handler/manifest.template.json', 'utf8'),
);
if (!handlerVersion || !semver.test(handlerVersion)) {
  throw new Error('handlers/mira-battery-handler/Cargo.toml must define a SemVer version');
}
if (handlerManifest.version !== handlerVersion) {
  throw new Error(
    `handler manifest version is ${handlerManifest.version} but Cargo.toml is ${handlerVersion}; bump both for a handler release`,
  );
}

const modelManifest = JSON.parse(await readFile('local-ai/model-manifest.json', 'utf8'));
if (!semver.test(modelManifest.version)) {
  throw new Error('local-ai/model-manifest.json must define a SemVer version');
}

for (const [label, packPath, expected] of [
  ['handler', 'src-tauri/resources/local-ai/handler.rillhandler', handlerManifest],
  ['model', 'src-tauri/resources/local-ai/model.rillpack', modelManifest],
]) {
  const bundled = JSON.parse(readZipEntry(packPath, 'manifest.json').toString('utf8'));
  for (const field of ['id', 'version', 'publisherKeyId', 'minRuntimeVersion']) {
    if (bundled[field] !== expected[field]) {
      throw new Error(
        `bundled ${label} pack ${packPath} has ${field}=${bundled[field]} but the manifest requires ${expected[field]}`,
      );
    }
  }
}
const indexBuilder = await readFile('scripts/build-local-ai-release-index.mjs', 'utf8');
if (!indexBuilder.includes('minRuntimeVersion: handlerMinRuntimeVersion')) {
  throw new Error('local AI release index must take the handler minRuntimeVersion from the manifest template');
}

const localAiCargo = await readFile('crates/mira-local-ai/Cargo.toml', 'utf8');
assertSynced(
  'crates/mira-local-ai/Cargo.toml mira-protocol dependency',
  localAiCargo,
  /^mira-protocol\s*=\s*\{\s*version\s*=\s*"(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)"/m,
  appVersion,
);

const citation = await readFile('CITATION.cff', 'utf8');
assertSynced('CITATION.cff', citation, /^version:\s*(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)/m, appVersion);

const roadmap = await readFile('ROADMAP.md', 'utf8');
assertSynced('ROADMAP.md', roadmap, /\*\*版本\s*(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)\s*\*\*/, appVersion);

for (const path of ['README.md', 'README.en.md']) {
  const readme = await readFile(path, 'utf8');
  for (const [label, pattern] of [
    ['macOS download', /releases\/latest\/download\/Mira_macOS_(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)_aarch64\.dmg/],
    ['Windows download', /releases\/latest\/download\/Mira_Windows_(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)_x64-setup\.exe/],
    ['Linux download', /releases\/latest\/download\/Mira_Linux_(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)_amd64\.AppImage/],
  ]) {
    assertSynced(`${path} ${label}`, readme, pattern, appVersion);
  }
}

console.log(`app version source: Cargo.toml [workspace.package].version = ${appVersion}`);
