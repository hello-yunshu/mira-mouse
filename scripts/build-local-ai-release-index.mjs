// SPDX-License-Identifier: AGPL-3.0-or-later
import { createHash } from 'node:crypto';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { basename, resolve } from 'node:path';
import {
  MIRA_INDEX_PUBLISHER_KEY_ID,
  MIRA_INDEX_PUBLIC_KEY_HEX,
  MIRA_RUNTIME_TARGETS,
  matchesTarget,
  verifyRillSignedIndex,
  verifySignedIndex,
} from './signed-release-index.mjs';
import {
  materializePublishedArtifact,
  reconcileSelectedArtifact,
  selectPublishedArtifact,
} from './local-ai-release-artifact-policy.mjs';

const [assetsDirArg, runtimeVersion, modelVersion, handlerVersion, tag, outputArg, currentIndexArg] =
  process.argv.slice(2);
if (!assetsDirArg || !runtimeVersion || !modelVersion || !handlerVersion || !tag || !outputArg) {
  throw new Error(
    'usage: build-local-ai-release-index.mjs ASSETS_DIR RUNTIME_VERSION MODEL_VERSION HANDLER_VERSION TAG OUTPUT [CURRENT_INDEX]',
  );
}

const assetsDir = resolve(assetsDirArg);
const miraReleaseUrl = (path) =>
  `https://github.com/hello-yunshu/mira-mouse/releases/download/${tag}/${basename(path)}`;
const describeLocal = (path) => {
  const bytes = readFileSync(path);
  if (bytes.length === 0) throw new Error(`empty local AI artifact: ${path}`);
  return {
    url: miraReleaseUrl(path),
    sha256: createHash('sha256').update(bytes).digest('hex'),
    size: statSync(path).size,
  };
};

// Runtime 二进制由 rill-ml releases 托管，从其 stable-index.json 提取 URL/SHA-256/size。
const RILL_ML_INDEX_URL = `https://github.com/hello-yunshu/rill-ml/releases/download/v${runtimeVersion}/stable-index.json`;

const handlerManifest = JSON.parse(
  readFileSync(resolve('handlers/mira-battery-handler/manifest.template.json'), 'utf8'),
);
if (handlerManifest.version !== handlerVersion) {
  throw new Error(
    `handler version ${handlerVersion} differs from manifest.template.json ${handlerManifest.version}`,
  );
}
const handlerMinRuntimeVersion = handlerManifest.minRuntimeVersion;
if (
  typeof handlerMinRuntimeVersion !== 'string' ||
  !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(handlerMinRuntimeVersion)
) {
  throw new Error('handler manifest template must define a stable minRuntimeVersion');
}

const artifactIdentity = (artifact) =>
  [
    artifact.kind,
    artifact.id,
    artifact.targetOs ?? '',
    artifact.targetArch ?? '',
    artifact.targetLibc ?? '',
  ].join('|');

async function preserveNewerPublishedArtifacts(candidates, currentIndexPath) {
  if (!currentIndexPath) return candidates;
  const current = JSON.parse(readFileSync(resolve(currentIndexPath), 'utf8'));
  verifySignedIndex(
    current,
    MIRA_INDEX_PUBLISHER_KEY_ID,
    MIRA_INDEX_PUBLIC_KEY_HEX,
    'current Mira local AI index',
  );
  if (current.payload.schemaVersion < 2 || current.payload.schemaVersion > 3) {
    throw new Error('current Mira local AI index has an unsupported schema version');
  }
  const published = new Map(current.payload.artifacts.map((artifact) => [artifactIdentity(artifact), artifact]));
  const localAssetPath = (candidate) => {
    if (candidate.kind === 'model' && candidate.id === 'mira-battery-model') return modelPath;
    if (candidate.kind === 'handler' && candidate.id === 'mira.battery.handler') return handlerPath;
    return null;
  };

  const selected = [];
  for (const candidate of candidates) {
    const previous = published.get(artifactIdentity(candidate));
    const artifact = reconcileSelectedArtifact(candidate, selectPublishedArtifact(candidate, previous));
    const path = localAssetPath(candidate);
    if (path && (await materializePublishedArtifact(path, candidate, artifact))) {
      console.log(
        `Materialized ${candidate.kind} ${candidate.id} from the selected published artifact ` +
          `${artifact.version} before signing the new index`,
      );
    }
    selected.push(artifact);
  }
  return selected;
}

async function fetchRuntimeArtifacts() {
  const response = await fetch(RILL_ML_INDEX_URL);
  if (!response.ok) {
    throw new Error(`fetch rill-ml stable-index.json: ${response.status} ${response.statusText}`);
  }
  const index = await response.json();
  verifyRillSignedIndex(index, 'rill-ml stable-index.json');
  const artifacts = index?.payload?.artifacts;
  if (index?.payload?.schemaVersion !== 3) {
    throw new Error('rill-ml stable-index.json does not use schema version 3');
  }
  if (!Array.isArray(artifacts)) {
    throw new Error('rill-ml stable-index.json missing payload.artifacts array');
  }
  return MIRA_RUNTIME_TARGETS.map((target) => {
    // schema v3 的 Linux runtime 同时存在 gnu / musl，Mira 只消费 gnu。
    const artifact = artifacts.find(
      (a) => a.kind === 'runtime' && a.id === 'rill-runtime' && matchesTarget(a, target),
    );
    if (!artifact) {
      throw new Error(
        `rill-ml stable-index.json has no runtime artifact for ${target.targetOs}-${target.targetArch}`,
      );
    }
    if (
      artifact.version !== runtimeVersion ||
      artifact.runtimeApiVersion !== 2 ||
      !artifact.url.startsWith(
        `https://github.com/hello-yunshu/rill-ml/releases/download/v${runtimeVersion}/`,
      )
    ) {
      throw new Error(`rill-ml runtime artifact contract mismatch for ${target.targetOs}-${target.targetArch}`);
    }
    return {
      kind: 'runtime',
      id: 'rill-runtime',
      version: runtimeVersion,
      runtimeApiVersion: 2,
      targetOs: target.targetOs,
      targetArch: target.targetArch,
      targetLibc: artifact.targetLibc,
      url: artifact.url,
      sha256: artifact.sha256,
      size: artifact.size,
    };
  });
}

const modelPath = resolve(assetsDir, 'model.rillpack');
const handlerPath = resolve(assetsDir, 'handler.rillhandler');
const runtimeArtifacts = await fetchRuntimeArtifacts();
const candidates = [
  ...runtimeArtifacts,
  {
    kind: 'model',
    id: 'mira-battery-model',
    version: modelVersion,
    runtimeApiVersion: 2,
    ...describeLocal(modelPath),
  },
  {
    kind: 'handler',
    id: 'mira.battery.handler',
    version: handlerVersion,
    runtimeApiVersion: 2,
    handlerApiVersion: 1,
    minRuntimeVersion: handlerMinRuntimeVersion,
    ...describeLocal(handlerPath),
  },
];
const artifacts = await preserveNewerPublishedArtifacts(candidates, currentIndexArg);

writeFileSync(resolve(outputArg), `${JSON.stringify({
  schemaVersion: 3,
  channel: 'stable',
  generatedAt: new Date().toISOString(),
  publisherKeyId: MIRA_INDEX_PUBLISHER_KEY_ID,
  artifacts,
}, null, 2)}\n`);
