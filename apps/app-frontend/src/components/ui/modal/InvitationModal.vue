<script setup lang="ts">
import { DownloadIcon, PlayIcon, RefreshCwIcon, SpinnerIcon, XIcon } from '@orbiont/assets'
import {
	Admonition,
	Avatar,
	Button,
	commonMessages,
	defineMessages,
	NewModal,
	useVIntl,
} from '@orbiont/ui'
import { computed, onUnmounted, ref, useTemplateRef } from 'vue'

import { getErrorMessage } from '@/helpers/install'
import { type InvitationPreview, open_invitation } from '@/helpers/invitation'

/**
 * Shows an `orbiont://join/...` link before doing anything with it. Any website
 * can open one, so it never installs or joins until the player agrees.
 */
const { formatMessage } = useVIntl()
const modal = useTemplateRef<InstanceType<typeof NewModal>>('modal')

const messages = defineMessages({
	header: { id: 'app.invitation.header', defaultMessage: 'Server invitation' },
	loading: { id: 'app.invitation.loading', defaultMessage: 'Loading the invitation…' },
	unavailable: {
		id: 'app.invitation.unavailable',
		defaultMessage:
			'The server is off or its owner no longer shares this invitation. Ask them to turn it on and try again.',
	},
	failed: { id: 'app.invitation.failed', defaultMessage: 'The invitation could not be loaded' },
	mods: {
		id: 'app.invitation.mods',
		defaultMessage: '{count, plural, one {# mod} other {# mods}}',
	},
	noMods: { id: 'app.invitation.no-mods', defaultMessage: 'This server does not need mods.' },
	others: {
		id: 'app.invitation.others',
		defaultMessage: 'These mods are not on Modrinth. Ask the server owner if you need them:',
	},
	gone: {
		id: 'app.invitation.gone',
		defaultMessage: 'Some mods are no longer on Modrinth and will not be installed.',
	},
	create: {
		id: 'app.invitation.create',
		defaultMessage: 'A new instance will be created with everything the server needs.',
	},
	update: {
		id: 'app.invitation.update',
		defaultMessage: 'The server has changed. The instance {instance} will be updated first.',
	},
	ready: {
		id: 'app.invitation.ready',
		defaultMessage: 'The instance {instance} already has everything the server needs.',
	},
	trust: {
		id: 'app.invitation.trust',
		defaultMessage:
			'Mods run code on your computer. Only continue if you trust the person who sent you this link.',
	},
	installAndPlay: {
		id: 'app.invitation.install-and-play',
		defaultMessage: 'Install and play',
	},
	updateAndPlay: { id: 'app.invitation.update-and-play', defaultMessage: 'Update and play' },
})

const link = ref('')
const loading = ref(false)
const problem = ref<string | null>(null)
const unavailable = ref(false)
const invitation = ref<InvitationPreview | null>(null)
let resolveAnswer: ((answer: InvitationPreview | null) => void) | null = null
// Another link may arrive while the previous one is still loading.
let generation = 0

const versionText = computed(() => {
	const current = invitation.value
	if (!current) return ''
	const game = `Minecraft ${current.game_version}`
	return current.loader ? `${game} · ${current.loader} ${current.loader_version}` : game
})
const planText = computed(() => {
	const instance = invitation.value?.instance
	if (!instance) return formatMessage(messages.create)
	return formatMessage(instance.ready ? messages.ready : messages.update, {
		instance: instance.name,
	})
})
const action = computed(() => {
	const instance = invitation.value?.instance
	if (!instance) return { icon: DownloadIcon, label: formatMessage(messages.installAndPlay) }
	return instance.ready
		? { icon: PlayIcon, label: formatMessage(commonMessages.playButton) }
		: { icon: RefreshCwIcon, label: formatMessage(messages.updateAndPlay) }
})

function settle(answer: InvitationPreview | null) {
	generation++
	resolveAnswer?.(answer)
	resolveAnswer = null
}

async function load() {
	const ticket = ++generation
	loading.value = true
	problem.value = null
	unavailable.value = false
	invitation.value = null
	try {
		const found = await open_invitation(link.value)
		if (ticket !== generation) return
		invitation.value = found
		unavailable.value = !found
	} catch (error) {
		if (ticket === generation) problem.value = getErrorMessage(error)
	} finally {
		if (ticket === generation) loading.value = false
	}
}

/** Resolves with the invitation only if the player accepts it. */
function ask(newLink: string): Promise<InvitationPreview | null> {
	settle(null)
	link.value = newLink
	modal.value?.show()
	void load()
	return new Promise((resolve) => {
		resolveAnswer = resolve
	})
}

function accept() {
	const accepted = invitation.value
	if (!accepted) return
	settle(accepted)
	modal.value?.hide()
}

onUnmounted(() => settle(null))
defineExpose({ ask })
</script>

<template>
	<NewModal
		ref="modal"
		:header="formatMessage(messages.header)"
		max-width="520px"
		width="520px"
		:on-hide="() => settle(null)"
	>
		<div class="flex flex-col gap-4" aria-live="polite" :aria-busy="loading">
			<p v-if="loading" class="m-0 flex items-center gap-2 text-secondary">
				<SpinnerIcon class="size-5 animate-spin motion-reduce:animate-none" aria-hidden="true" />
				{{ formatMessage(messages.loading) }}
			</p>
			<Admonition
				v-else-if="unavailable"
				type="warning"
				:body="formatMessage(messages.unavailable)"
			/>
			<Admonition
				v-else-if="problem"
				type="critical"
				:header="formatMessage(messages.failed)"
				:body="problem"
			/>
			<template v-else-if="invitation">
				<div class="flex flex-col gap-1">
					<h2 class="m-0 break-words text-xl font-semibold text-contrast">
						<bdi>{{ invitation.name }}</bdi>
					</h2>
					<p dir="ltr" class="m-0 break-all text-secondary rtl:text-right">
						{{ invitation.address }}
					</p>
					<p class="m-0 text-secondary">{{ versionText }}</p>
				</div>
				<p class="m-0">{{ planText }}</p>
				<p v-if="invitation.mods.length" class="m-0 text-sm text-secondary">
					{{ formatMessage(messages.trust) }}
				</p>

				<section v-if="invitation.mods.length" class="flex flex-col gap-2">
					<h3 class="m-0 text-base font-semibold text-contrast">
						{{ formatMessage(messages.mods, { count: invitation.mods.length }) }}
					</h3>
					<ul
						tabindex="0"
						:aria-label="formatMessage(messages.mods, { count: invitation.mods.length })"
						class="m-0 flex max-h-48 list-none flex-col gap-2 overflow-y-auto rounded-xl bg-surface-2 p-3"
					>
						<li
							v-for="(mod, index) in invitation.mods"
							:key="index"
							class="flex min-w-0 items-center gap-2"
						>
							<Avatar :src="mod.icon_url ?? undefined" alt="" size="28px" no-shadow />
							<span dir="auto" class="truncate text-contrast">{{ mod.title }}</span>
						</li>
					</ul>
				</section>
				<p v-else-if="!invitation.others.length && !invitation.gone" class="m-0 text-secondary">
					{{ formatMessage(messages.noMods) }}
				</p>

				<Admonition v-if="invitation.gone" type="warning" :body="formatMessage(messages.gone)" />
				<Admonition v-if="invitation.others.length" type="warning">
					<p class="m-0">{{ formatMessage(messages.others) }}</p>
					<ul class="mb-0 mt-2 max-h-32 overflow-y-auto ps-5">
						<li v-for="(other, index) in invitation.others" :key="index" class="break-words">
							<bdi>{{ other }}</bdi>
						</li>
					</ul>
				</Admonition>
			</template>
		</div>

		<template #actions>
			<div class="flex flex-wrap justify-end gap-2">
				<Button type="outlined" @click="modal?.hide()">
					<XIcon aria-hidden="true" />
					{{ formatMessage(commonMessages.cancelButton) }}
				</Button>
				<Button v-if="unavailable || problem" type="colored" @click="load">
					<RefreshCwIcon aria-hidden="true" />
					{{ formatMessage(commonMessages.retryButton) }}
				</Button>
				<Button v-else type="colored" :disabled="!invitation" @click="accept">
					<component :is="action.icon" aria-hidden="true" />
					{{ action.label }}
				</Button>
			</div>
		</template>
	</NewModal>
</template>
