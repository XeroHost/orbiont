import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

import { verifyGlibBackport } from './glib-backport-integrity.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))

// sqlx's lockfile includes optional MySQL dependencies even though Orbiont only
// enables SQLite. Do not accept this exception if RSA enters any supported build.
const tree = spawnSync(
	'cargo',
	[
		'tree',
		'--locked',
		'--workspace',
		'--target',
		'all',
		'--all-features',
		'--edges',
		'normal,build',
		'--prefix',
		'none',
	],
	{ cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 },
)
if (tree.error || tree.status !== 0) {
	process.stderr.write(tree.stderr || String(tree.error))
	process.exit(1)
}
if (/^rsa v/m.test(tree.stdout)) {
	console.error('RSA is reachable in the build graph. RUSTSEC-2023-0071 cannot be excepted.')
	process.exit(1)
}
console.log(
	'RUSTSEC-2023-0071: optional lockfile dependency; RSA absent from all-platform build graph.',
)
const metadata = spawnSync(
	'cargo',
	['metadata', '--locked', '--all-features', '--format-version', '1'],
	{
		cwd: root,
		encoding: 'utf8',
		maxBuffer: 32 * 1024 * 1024,
	},
)
if (metadata.error || metadata.status !== 0) {
	process.stderr.write(metadata.stderr || String(metadata.error))
	process.exit(1)
}
try {
	verifyGlibBackport(root, JSON.parse(metadata.stdout))
} catch (error) {
	console.error(error.message)
	process.exit(1)
}
console.log('RUSTSEC-2024-0429: reviewed upstream fix verified in the resolved local GLib source.')

// zbus is fixed in 6.9.0, but the stable Tauri plugins (opener, single-instance)
// still require zbus 5. The flaw lets a local program cut Orbiont off from D-Bus;
// it exposes no data and runs no code. Accept it only while zbus stays out of the
// Windows and macOS builds, and remove this once the plugins move to zbus 6.9.
for (const target of ['x86_64-pc-windows-msvc', 'x86_64-apple-darwin', 'aarch64-apple-darwin']) {
	const targetTree = spawnSync(
		'cargo',
		[
			'tree',
			'--locked',
			'--workspace',
			'--target',
			target,
			'--all-features',
			'--edges',
			'normal,build',
			'--prefix',
			'none',
		],
		{ cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 },
	)
	if (targetTree.error || targetTree.status !== 0) {
		process.stderr.write(targetTree.stderr || String(targetTree.error))
		process.exit(1)
	}
	if (/^zbus v/m.test(targetTree.stdout)) {
		console.error(`zbus is reachable on ${target}. RUSTSEC-2026-0724 cannot be excepted.`)
		process.exit(1)
	}
}
console.log('RUSTSEC-2026-0724: local D-Bus denial of service, Linux only; no compatible fix yet.')
const audit = spawnSync(
	'cargo',
	[
		'audit',
		'--ignore',
		'RUSTSEC-2023-0071',
		'--ignore',
		'RUSTSEC-2024-0429',
		'--ignore',
		'RUSTSEC-2026-0724',
	],
	{ cwd: root, stdio: 'inherit' },
)
if (audit.error) console.error(audit.error.message)
process.exit(audit.status ?? 1)
