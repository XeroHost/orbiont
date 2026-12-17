import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { test } from 'node:test'

import * as vue from 'vue'

const ts = createRequire(import.meta.url)('typescript')
const source = readFileSync(
	new URL(
		'../../../packages/ui/src/layouts/shared/content-tab/composables/content-search.ts',
		import.meta.url,
	),
	'utf8',
)

function loadContentSearch(route, router) {
	const imports = {
		vue,
		'vue-router': {
			useRoute: () => route,
			useRouter: () => router,
		},
		'fuse.js': {
			default: class Fuse {
				setCollection() {}
				search() {
					return []
				}
			},
		},
	}
	const module = { exports: {} }
	new Function(
		'require',
		'module',
		'exports',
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
	)
	return module.exports
}

test('content search restores its query param and keeps it in the route query', async () => {
	const route = vue.reactive({
		path: '/instance/test',
		query: { i: 'test', q: 'sodium' },
	})
	const replacements = []
	const router = {
		replace(location) {
			replacements.push(location)
		},
	}
	const scope = vue.effectScope()
	try {
		const { useContentSearch } = loadContentSearch(route, router)
		const { searchQuery } = scope.run(() =>
			useContentSearch(vue.ref([]), ['project.title'], { queryParam: 'q' }),
		)

		assert.equal(searchQuery.value, 'sodium')
		assert.equal(replacements.length, 0)

		searchQuery.value = 'lithium'
		await vue.nextTick()
		assert.equal(replacements.length, 1)
		assert.deepEqual(replacements[0], { query: { i: 'test', q: 'lithium' } })

		searchQuery.value = ''
		await vue.nextTick()
		assert.equal(replacements.length, 2)
		assert.equal(replacements[1].query.i, 'test')
		assert.equal(replacements[1].query.q, undefined)

		route.path = '/project/other'
		searchQuery.value = 'ignored'
		await vue.nextTick()
		assert.equal(replacements.length, 2)
	} finally {
		scope.stop()
	}
})
