<script setup>
import { BoxIcon, FolderSearchIcon } from '@orbiont/assets'
import {
	defineMessages,
	IconButton,
	Input,
	Slider,
	Toggle,
	useSavable,
	useVIntl,
} from '@orbiont/ui'
import { open } from '@tauri-apps/plugin-dialog'
import { ref } from 'vue'

import ContentStorageSettings from '@/components/ui/settings/instances/ContentStorageSettings.vue'
import { useAppSettings } from '@/composables/use-app-settings.ts'
import { useSettingsChanges } from '@/composables/use-settings-changes'
import { get, set } from '@/helpers/settings.ts'

const { formatMessage } = useVIntl()
const appSettings = useAppSettings()
const persistedSettings = ref(await get())
const alwaysShowCopyDetailsFlag = 'always_show_copy_details'

const draft = useSavable(
	() => ({
		custom_dir: persistedSettings.value.custom_dir,
		max_concurrent_downloads: persistedSettings.value.max_concurrent_downloads,
		max_concurrent_writes: persistedSettings.value.max_concurrent_writes,
		alwaysShowCopyDetails:
			persistedSettings.value.feature_flags[alwaysShowCopyDetailsFlag] ?? false,
	}),
	async (changes) => {
		const { alwaysShowCopyDetails, ...settingsChanges } = changes
		const nextSettings = { ...(await get()), ...settingsChanges }
		if ('custom_dir' in settingsChanges)
			nextSettings.custom_dir = settingsChanges.custom_dir || null
		if (alwaysShowCopyDetails !== undefined) {
			nextSettings.feature_flags = {
				...nextSettings.feature_flags,
				[alwaysShowCopyDetailsFlag]: alwaysShowCopyDetails,
			}
		}
		await set(nextSettings)
		persistedSettings.value = nextSettings
		if (alwaysShowCopyDetails !== undefined) {
			appSettings.featureFlags[alwaysShowCopyDetailsFlag] = alwaysShowCopyDetails
		}
	},
)
const settings = draft.current
useSettingsChanges('resource-management', {
	hasChanges: () => draft.hasChanges.value,
	getOriginal: () => draft.saved.value,
	getModified: () => draft.changes.value,
	isSaving: () => draft.saving.value,
	reset: draft.reset,
	save: draft.save,
})

const messages = defineMessages({
	appDirectoryTitle: {
		id: 'app.settings.resource-management.app-directory.title',
		defaultMessage: 'App directory',
	},
	appDirectoryDescription: {
		id: 'app.settings.resource-management.app-directory.description',
		defaultMessage:
			'Where {productName} stores instances and other files. Changes take effect after restarting the app.',
	},
	selectAppDirectory: {
		id: 'app.settings.resource-management.app-directory.select',
		defaultMessage: 'Select a new app directory',
	},
	browseAppDirectory: {
		id: 'app.settings.resource-management.app-directory.browse',
		defaultMessage: 'Browse for an app directory',
	},
	maximumConcurrentDownloadsTitle: {
		id: 'app.settings.resource-management.maximum-concurrent-downloads.title',
		defaultMessage: 'Maximum concurrent downloads',
	},
	maximumConcurrentDownloadsDescription: {
		id: 'app.settings.resource-management.maximum-concurrent-downloads.description',
		defaultMessage:
			'Number of files the app can download at once. Lower this if downloads are unreliable on your connection. Requires an app restart.',
	},
	maximumConcurrentWritesTitle: {
		id: 'app.settings.resource-management.maximum-concurrent-writes.title',
		defaultMessage: 'Maximum concurrent writes',
	},
	maximumConcurrentWritesDescription: {
		id: 'app.settings.resource-management.maximum-concurrent-writes.description',
		defaultMessage:
			'Number of files the app can write to disk at once. Lower this if you frequently encounter I/O errors. Requires an app restart.',
	},
	alwaysShowCopyDetailsTitle: {
		id: 'app.settings.resource-management.always-show-copy-details.title',
		defaultMessage: 'Always show copy details',
	},
	alwaysShowCopyDetailsDescription: {
		id: 'app.settings.resource-management.always-show-copy-details.description',
		defaultMessage:
			'Show the Copy details action while an install is queued or running. It is always available for failed or interrupted installs.',
	},
})

async function findLauncherDir() {
	const newDir = await open({
		multiple: false,
		directory: true,
		title: formatMessage(messages.selectAppDirectory),
	})

	if (newDir) {
		settings.value.custom_dir = newDir
	}
}
</script>

<template>
	<div class="flex flex-col gap-6">
		<ContentStorageSettings />
		<div class="flex flex-col gap-2.5">
			<h2 class="m-0 text-lg font-semibold text-contrast">
				{{ formatMessage(messages.appDirectoryTitle) }}
			</h2>
			<Input
				id="appDir"
				v-model="settings.custom_dir"
				:icon="BoxIcon"
				type="text"
				wrapper-class="w-full"
			>
				<template #right>
					<IconButton
						v-tooltip="formatMessage(messages.browseAppDirectory)"
						:label="formatMessage(messages.browseAppDirectory)"
						class="ml-1.5"
						@click="findLauncherDir"
					>
						<FolderSearchIcon aria-hidden="true" />
					</IconButton>
				</template>
			</Input>
			<p class="m-0 leading-tight text-secondary">
				{{ formatMessage(messages.appDirectoryDescription) }}
			</p>
		</div>

		<div class="flex items-center justify-between gap-4">
			<div>
				<h2 class="m-0 text-lg font-semibold text-contrast">
					{{ formatMessage(messages.alwaysShowCopyDetailsTitle) }}
				</h2>
				<p class="m-0 mt-1">
					{{ formatMessage(messages.alwaysShowCopyDetailsDescription) }}
				</p>
			</div>
			<Toggle id="always-show-copy-details" v-model="settings.alwaysShowCopyDetails" />
		</div>

		<div class="flex flex-col gap-2.5">
			<h2 class="m-0 text-lg font-semibold text-contrast mt-4">
				{{ formatMessage(messages.maximumConcurrentDownloadsTitle) }}
			</h2>
			<Slider
				id="max-downloads"
				v-model="settings.max_concurrent_downloads"
				:min="1"
				:max="10"
				:step="1"
			/>
			<p class="m-0 leading-tight text-secondary">
				{{ formatMessage(messages.maximumConcurrentDownloadsDescription) }}
			</p>
		</div>

		<div class="flex flex-col gap-2.5">
			<h2 class="mt-0 m-0 text-lg font-semibold text-contrast">
				{{ formatMessage(messages.maximumConcurrentWritesTitle) }}
			</h2>
			<Slider
				id="max-writes"
				v-model="settings.max_concurrent_writes"
				:min="1"
				:max="50"
				:step="1"
			/>
			<p class="m-0 leading-tight text-secondary">
				{{ formatMessage(messages.maximumConcurrentWritesDescription) }}
			</p>
		</div>
	</div>
</template>
