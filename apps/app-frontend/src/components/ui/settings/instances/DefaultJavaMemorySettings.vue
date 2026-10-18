<script setup lang="ts">
import LaunchOptions from './instances-synced-settings/launch-options.vue'
import JavaSettings from './JavaSettings.vue'
</script>

<template>
	<div class="flex flex-col gap-6">
		<LaunchOptions section="java" />
		<div class="border-0 border-t border-solid border-surface-5 pt-6">
			<JavaSettings />
		</div>
	</div>
</template>
