import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { test } from 'node:test'

import * as vue from 'vue'

const ts = createRequire(import.meta.url)('typescript')
const source = readFileSync(
	new URL('../src/app/runtime/use-viewport-scroll-restore.ts', import.meta.url),
	'utf8',
)

function loadScrollRestore(environment) {
	const imports = {
		vue,
		'vue-router': {
			useRouter: () => {
				throw new Error('useRouter should not be called by createViewportScrollRestore')
			},
		},
	}
	const module = { exports: {} }
	new Function(
		'require',
		'module',
		'exports',
		'document',
		'window',
		'performance',
		'requestAnimationFrame',
		ts.transpileModule(source, {
			compilerOptions: {
				module: ts.ModuleKind.CommonJS,
				target: ts.ScriptTarget.ES2022,
			},
		}).outputText,
	)(
		(name) => {
			assert.ok(name in imports, `Unexpected import ${name}`)
			return imports[name]
		},
		module,
		module.exports,
		environment.document,
		environment.window,
		environment.performance,
		environment.requestAnimationFrame,
	)
	return module.exports
}

function createEnvironment() {
	const viewport = {
		scrollTop: 0,
		maxScroll: Infinity,
		scrollTo(_x, y) {
			this.scrollTop = Math.min(y, this.maxScroll)
		},
	}
	const frames = []
	const windowListeners = new Map()
	const document = {
		querySelector(selector) {
			assert.equal(selector, '.app-viewport')
			return viewport
		},
	}
	const window = {
		addEventListener(type, handler) {
			const listeners = windowListeners.get(type) ?? []
			listeners.push(handler)
			windowListeners.set(type, listeners)
		},
		removeEventListener(type, handler) {
			windowListeners.set(
				type,
				(windowListeners.get(type) ?? []).filter((item) => item !== handler),
			)
		},
	}
	const environment = {
		viewport,
		document,
		window,
		windowListeners,
		performance: { now: () => 0 },
		requestAnimationFrame(callback) {
			frames.push(callback)
			return frames.length
		},
		flushFrame() {
			for (const callback of frames.splice(0)) callback()
		},
	}
	return environment
}

function createFakeRouter() {
	const before = []
	const after = []
	const history = []
	return {
		options: {
			history: {
				listen(callback) {
					history.push(callback)
					return () => history.splice(history.indexOf(callback), 1)
				},
			},
		},
		beforeEach(callback) {
			before.push(callback)
			return () => before.splice(before.indexOf(callback), 1)
		},
		afterEach(callback) {
			after.push(callback)
			return () => after.splice(after.indexOf(callback), 1)
		},
		navigate(to, from, { historyNavigation = false } = {}) {
			if (historyNavigation) for (const callback of [...history]) callback()
			for (const callback of [...before]) callback(to, from)
			for (const callback of [...after]) callback(to, from, undefined)
		},
	}
}

const browse = {
	path: '/browse/mod',
	fullPath: '/browse/mod',
	meta: { saveScroll: true },
}
const project = { path: '/project/a', fullPath: '/project/a', meta: {} }
const home = { path: '/', fullPath: '/', meta: { manualScroll: true } }

test('saved routes restore scroll on history navigation while manual routes keep their own', () => {
	const environment = createEnvironment()
	const router = createFakeRouter()
	const { createViewportScrollRestore } = loadScrollRestore(environment)
	const restore = createViewportScrollRestore(router)

	environment.viewport.scrollTop = 420
	router.navigate(project, browse)
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 420)
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 0)

	router.navigate(browse, project, { historyNavigation: true })
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 420)
	for (const listeners of environment.windowListeners.values()) {
		assert.equal(listeners.length, 0)
	}

	environment.viewport.scrollTop = 200
	router.navigate(home, browse)
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 200)

	router.navigate(project, home)
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 0)

	restore.dispose()
})

test('restore retries until content is tall enough and cancels on user interaction', () => {
	const environment = createEnvironment()
	const router = createFakeRouter()
	const { createViewportScrollRestore } = loadScrollRestore(environment)
	const restore = createViewportScrollRestore(router)

	environment.viewport.scrollTop = 500
	router.navigate(project, browse)
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 0)

	environment.viewport.maxScroll = 100
	router.navigate(browse, project, { historyNavigation: true })
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 100)

	environment.viewport.maxScroll = Infinity
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 500)

	environment.viewport.scrollTop = 500
	router.navigate(project, browse)
	environment.flushFrame()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 0)
	router.navigate(browse, project, { historyNavigation: true })
	environment.flushFrame()
	const wheelHandlers = environment.windowListeners.get('wheel') ?? []
	for (const handler of [...wheelHandlers]) handler()
	environment.flushFrame()
	assert.equal(environment.viewport.scrollTop, 0)

	restore.dispose()
})
