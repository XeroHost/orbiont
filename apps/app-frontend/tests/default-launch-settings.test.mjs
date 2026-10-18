import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { test } from 'node:test'

import ts from 'typescript'
import * as vue from 'vue'
import { compileScript, parse } from 'vue/compiler-sfc'

const require = createRequire(new URL('../../../packages/ui/package.json', import.meta.url))
function load(source, imports) {
	const code = ts.transpileModule(source, {
		compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
	}).outputText
	const exports = {}
	new Function('require', 'exports', code)((id) => {
		if (id in imports) return imports[id]
		throw new Error(`Unexpected import ${id}`)
	}, exports)
	return exports
}
const { useSavable } = load(
	readFileSync(new URL('../../../packages/ui/src/utils/savable.ts', import.meta.url), 'utf8'),
	{ vue, 'es-toolkit': require('es-toolkit') },
)
const script = compileScript(
	parse(
		readFileSync(
			new URL(
				'../src/components/ui/settings/instances/instances-synced-settings/launch-options.vue',
				import.meta.url,
			),
			'utf8',
		),
	).descriptor,
	{ id: 'default-launch-settings' },
).content

function fixture(section, resolution = [854, 480]) {
	let disk = {
		force_fullscreen: false,
		game_resolution: resolution,
		memory: { maximum: 4096 },
		hooks: { pre_launch: null, wrapper: null, post_exit: null },
		extra_launch_args: [],
		custom_env_vars: [],
		locale: 'es-419',
	}
	let controller
	const data = vue.ref(structuredClone(disk))
	const settingsApi = {
		appSettingsKeys: { all: ['app-settings'], update: ['app-settings', 'update'] },
		appSettingsQueryOptions: () => ({}),
		get: async () => structuredClone(disk),
		set: async (value) => {
			disk = structuredClone(value)
		},
		parseEnvVars: (value) =>
			value
				.split(' ')
				.filter(Boolean)
				.map((entry) => entry.split('=')),
		serializeEnvVars: (values) => values.map((entry) => entry.join('=')).join(' '),
	}
	const component = load(script, {
		vue,
		'@orbiont/assets': {},
		'@orbiont/ui': {
			useSavable,
			defineMessages: (value) => value,
			useVIntl: () => ({ formatMessage: (message) => message.defaultMessage }),
			injectNotificationManager: () => ({ handleError() {} }),
		},
		'@tanstack/vue-query': {
			useQuery: () => ({ data, error: vue.ref(null) }),
			useQueryClient: () => ({
				cancelQueries: async () => {},
				invalidateQueries: async () => {},
				setQueryData() {},
				isMutating: () => 1,
			}),
			useMutation: (options) => ({ mutateAsync: async (value) => options.mutationFn(value) }),
		},
		'@/composables/use-settings-changes': {
			useSettingsChanges: (_key, value) => {
				controller = value
			},
		},
		'@/composables/useMemorySlider': {
			default: () => ({ maxMemory: vue.ref(16384), snapPoints: vue.ref([]), memoryQuery: {} }),
		},
		'@/helpers/settings': settingsApi,
	}).default
	const scope = vue.effectScope()
	const state = scope.run(() => component.setup(vue.reactive({ section }), { expose() {} }))
	return {
		state,
		controller,
		disk: () => disk,
		external: (changes) => Object.assign(disk, changes),
		dispose: () => scope.stop(),
	}
}

test('saving window defaults preserves newer Java and hook settings', async () => {
	const view = fixture('window')
	try {
		view.state.settings.value.game_resolution = [1920, 1080]
		view.external({
			memory: { maximum: 8192 },
			hooks: { pre_launch: 'echo ready', wrapper: null, post_exit: null },
		})
		await view.controller.save()
		assert.deepEqual(view.disk().game_resolution, [1920, 1080])
		assert.equal(view.disk().memory.maximum, 8192)
		assert.equal(view.disk().hooks.pre_launch, 'echo ready')
		assert.equal(view.disk().locale, 'es-419')
	} finally {
		view.dispose()
	}
})

test('Java defaults can be saved independently of invalid legacy window settings', async () => {
	const view = fixture('java', [0, 0])
	try {
		view.state.settings.value.memory.maximum = 6144
		assert.equal(view.controller.canSave(), true)
		await view.controller.save()
		assert.equal(view.disk().memory.maximum, 6144)
		assert.deepEqual(view.disk().game_resolution, [0, 0])
	} finally {
		view.dispose()
	}
})

test('saving launch hooks preserves window changes made outside the tab', async () => {
	const view = fixture('hooks')
	try {
		view.state.settings.value.hooks.post_exit = 'echo finished'
		view.external({ game_resolution: [1280, 720], force_fullscreen: true })
		await view.controller.save()
		assert.equal(view.disk().hooks.post_exit, 'echo finished')
		assert.deepEqual(view.disk().game_resolution, [1280, 720])
		assert.equal(view.disk().force_fullscreen, true)
	} finally {
		view.dispose()
	}
})

test('window defaults still reject invalid resolutions without saving them', async () => {
	const view = fixture('window')
	try {
		view.state.settings.value.game_resolution = [0, -1]
		assert.equal(view.controller.canSave(), false)
		await assert.rejects(view.controller.save(), /Choose a valid value/)
		assert.deepEqual(view.disk().game_resolution, [854, 480])
	} finally {
		view.dispose()
	}
})
