import type { Labrinth } from '@orbiont/api-client'
import type { ComputedRef, Ref } from 'vue'

import type { ButtonMenuOption } from '#ui/components/base/buttons'
import type { UpdateAllSelection } from '#ui/components/modal/update-all-modal/update-all-modal-types'
import { createContext } from '#ui/providers/create-context'

import type {
	ContentActionWarning,
	ContentCardTableItem,
	ContentItem,
	ManagedContentCardData,
} from '../types'

export interface ManagedContentData {
	card: ManagedContentCardData
	disabled?: boolean
	disabledText?: string
}

export interface ContentDependencyWarning {
	items: ContentItem[]
	dependents: Array<{
		item: ContentItem
		dependencies: ContentItem[]
	}>
}

export interface ContentManagerContext {
	// Data
	items: Ref<ContentItem[]> | ComputedRef<ContentItem[]>
	loading: Ref<boolean>
	error: Ref<Error | null>

	// Managed content
	managedContent: Ref<ManagedContentData | null> | ComputedRef<ManagedContentData | null>
	isPackLocked: Ref<boolean> | ComputedRef<boolean>

	// Guards
	isBusy: Ref<boolean> | ComputedRef<boolean>
	busyMessage?: Ref<string | null> | ComputedRef<string | null>
	skipNonEssentialWarnings?: Ref<boolean> | ComputedRef<boolean>
	disableAddContent?: Ref<boolean> | ComputedRef<boolean>
	disableAddContentTooltip?: string

	// Labelling
	contentTypeLabel: Ref<string> | ComputedRef<string>
	currentGameVersion?: Ref<string> | ComputedRef<string>
	currentLoader?: Ref<string> | ComputedRef<string>
	getTypeLabel?: (type: string) => string | undefined

	// Core actions
	toggleEnabled: (item: ContentItem) => Promise<void>
	deleteItem: (item: ContentItem) => Promise<void>
	refresh: () => Promise<void>
	browse: () => void
	uploadFiles: () => void

	// Bulk actions (optional â€” when provided, used instead of one-by-one loops)
	bulkDeleteItems?: (items: ContentItem[]) => Promise<void>
	bulkEnableItems?: (items: ContentItem[]) => Promise<void>
	bulkDisableItems?: (items: ContentItem[]) => Promise<void>
	canDeleteItem?: (item: ContentItem) => boolean
	canToggleItem?: (item: ContentItem) => boolean
	getDeleteWarning?: (items: ContentItem[]) => ContentActionWarning | null
	getDisableWarning?: (items: ContentItem[]) => ContentActionWarning | null
	confirmAction?: (action: 'enable' | 'disable', items: ContentItem[]) => Promise<boolean>
	confirmDeleteItems?: (items: ContentItem[]) => Promise<boolean | undefined>
	getDeleteDependencyWarning?: (
		items: ContentItem[],
	) => ContentDependencyWarning | null | Promise<ContentDependencyWarning | null>

	// Update support (optional per-platform)
	hasUpdateSupport: boolean
	bulkUpdatesInBackground?: boolean
	canBulkUpdateItem?: (item: ContentItem) => boolean
	validateBulkUpdateSelections?: (selections: UpdateAllSelection[]) => Promise<void>
	getUpdateVersions?: (projectId: string) => Promise<Labrinth.Versions.v2.Version[]>
	getUpdateVersion?: (versionId: string) => Promise<Labrinth.Versions.v2.Version>
	updateItem?: (id: string) => void
	bulkUpdateSelections?: (
		selections: UpdateAllSelection[],
		onProgress?: (completed: number) => void,
	) => Promise<void>

	// Managed-content actions (optional)
	runManagedContentPrimaryAction?: (event?: MouseEvent) => void
	viewManagedContent?: () => void
	unlinkModpack?: () => void
	openManagedContentSettings?: () => void

	// Switch version (optional)
	switchVersion?: (item: ContentItem) => void

	// Per-item overflow menu (optional)
	getOverflowOptions?: (item: ContentItem) => ButtonMenuOption[]

	// Share support (optional â€” when undefined, share button becomes hidden entirely)
	shareItems?: (items: ContentItem[], format: 'names' | 'file-names' | 'urls' | 'markdown') => void

	// Stable per-row identity. ContentItem.id can be a content hash, so it is not always unique.
	getItemId?: (item: ContentItem) => string

	// Bulk operation guard â€” set by layout, checked by providers to suppress refreshes
	isBulkOperating?: Ref<boolean>

	// Deletion context (controls modal variant)
	deletionContext?: 'instance' | 'server'
	showEnvironmentWarnings?: boolean

	// Table item mapping (link generation differs per platform)
	mapToTableItem: (item: ContentItem) => ContentCardTableItem

	// Filter persistence key â€” when set, filter and sort settings are saved/restored via sessionStorage
	filterPersistKey?: string
	searchQueryParam?: string
	showSharedContentFilter?: Ref<boolean> | ComputedRef<boolean>
}

export const [injectContentManager, provideContentManager] = createContext<ContentManagerContext>(
	'ContentPageLayout',
	'contentManagerContext',
)
