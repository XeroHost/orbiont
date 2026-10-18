import { ref } from 'vue'

import type { UpdateAllSelection } from './update-all-modal-types'

export function useUpdateAllValidation(
	validate: () => ((selections: UpdateAllSelection[]) => Promise<void>) | undefined,
) {
	const validating = ref(false)
	const validationError = ref<string | null>(null)
	let request = 0
	function reset() {
		++request
		validating.value = false
		validationError.value = null
	}
	async function run(selections: UpdateAllSelection[]) {
		const current = ++request
		validating.value = true
		validationError.value = null
		try {
			await validate()?.(selections)
			return current === request
		} catch (error) {
			if (current === request) {
				// Native IPC rejects with a serialized { field_name, message }, not an Error.
				validationError.value =
					typeof error === 'object' &&
					error !== null &&
					'message' in error &&
					typeof error.message === 'string'
						? error.message
						: String(error)
			}
			return false
		} finally {
			if (current === request) validating.value = false
		}
	}
	return { validating, validationError, run, reset }
}
