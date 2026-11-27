import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const authorities = new Set([
  path.join(repoRoot, 'apis/app-api/iot/sdkwork-aiot-app-api.openapi.json'),
  path.join(repoRoot, 'apis/backend-api/iot/sdkwork-aiot-backend-api.openapi.json'),
]);

const removeRefs = new Set([
  '#/components/parameters/SdkworkTenantId',
  '#/components/parameters/SdkworkOrganizationId',
  '#/components/parameters/SdkworkUserId',
  '#/components/parameters/SdkworkDataScope',
  '#/components/parameters/SdkworkPermissionScope',
]);

function readOption(name) {
  const index = process.argv.indexOf(name);
  if (index < 0 || !process.argv[index + 1]) {
    throw new Error(`${name} <path> is required`);
  }
  return path.resolve(process.argv[index + 1]);
}

const inputPath = readOption('--input');
const outputPath = readOption('--output');
if (!authorities.has(inputPath)) {
  throw new Error(`input must name an AIoT authority OpenAPI document: ${inputPath}`);
}
if (inputPath === outputPath) {
  throw new Error('derived generator input must not overwrite authority OpenAPI');
}
if (outputPath.startsWith(`${path.join(repoRoot, 'apis')}${path.sep}`)) {
  throw new Error('derived generator input must be written outside apis/');
}
if (outputPath.startsWith(`${path.join(repoRoot, 'sdks')}${path.sep}`)) {
  const generatedRoot = path.join(repoRoot, 'sdks');
  const relative = path.relative(generatedRoot, outputPath);
  if (relative.split(path.sep).includes('generated')) {
    throw new Error('derived generator input must be written outside generated SDK output');
  }
}

const doc = JSON.parse(fs.readFileSync(inputPath, 'utf8'));

for (const pathItem of Object.values(doc.paths ?? {})) {
  if (!pathItem || typeof pathItem !== 'object' || !Array.isArray(pathItem.parameters)) {
    continue;
  }
  pathItem.parameters = pathItem.parameters.filter((entry) => !removeRefs.has(entry?.$ref));
  if (pathItem.parameters.length === 0) {
    delete pathItem.parameters;
  }
}

for (const key of [
  'SdkworkTenantId',
  'SdkworkOrganizationId',
  'SdkworkUserId',
  'SdkworkDataScope',
  'SdkworkPermissionScope',
]) {
  delete doc.components.parameters[key];
}

fs.mkdirSync(path.dirname(outputPath), { recursive: true });
fs.writeFileSync(outputPath, `${JSON.stringify(doc, null, 2)}\n`);
console.log(`derived SDK input written to ${outputPath}; authority left unchanged`);
