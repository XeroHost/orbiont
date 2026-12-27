import { invoke } from '@tauri-apps/api/core'

import type { AppEvents } from '@/providers/app-events'

import {
	install_create_modpack_instance,
	install_pack_to_existing_instance,
	installJobInstanceId,
	wait_for_install_job,
} from './install'
import { add_server_to_instance, start_join_server } from './worlds'

/** What a server made with Fogat asks for, already checked by the core. */
export interface InvitationPreview {
	name: string
	address: string
	game_version: string
	loader: string | null
	loader_version: string | null
	mods: { title: string; icon_url: string | null }[]
	/** Mods that are not on Modrinth, by name. */
	others: string[]
	/** How many are no longer on Modrinth. */
	gone: number
	pack_path: string
	instance: { id: string; name: string; ready: boolean } | null
}

/** `null` when the server is off or no longer shares an invitation. */
export async function open_invitation(link: string) {
	return await invoke<InvitationPreview | null>('plugin:orbiont|orbiont_open_invitation', { link })
}

/** Installs or updates what the server needs, only if needed, and joins it. */
export async function accept_invitation(events: AppEvents, invitation: InvitationPreview) {
	const { address, instance, name } = invitation
	const pack = { type: 'fromFile' as const, path: invitation.pack_path }
	let instanceId = instance?.id ?? null

	if (instance && !instance.ready) {
		// The player may have renamed it.
		const job = await install_pack_to_existing_instance(instance.id, pack, { name: instance.name })
		await wait_for_install_job(events, job.job_id)
	} else if (!instance) {
		const started = await install_create_modpack_instance(pack)
		const job = await wait_for_install_job(events, started.job_id)
		instanceId = installJobInstanceId(job)
		if (instanceId) await add_server_to_instance(instanceId, name, address, 'prompt')
	}

	if (!instanceId) throw new Error('The invitation did not create an instance')
	return await start_join_server(instanceId, address)
}
