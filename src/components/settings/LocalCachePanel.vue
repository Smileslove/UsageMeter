<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { getDeepSeekHarnessScanStatus, getOpenCodeSchemaStatus, type DeepSeekHarnessScanStatus, type OpenCodeSchemaStatus } from '../../api/usageApi'
import { useMonitorStore } from '../../stores/monitor'
import { t } from '../../i18n'
import LobeIcon from '../LobeIcon.vue'
import { TOOL_LOBE_ICONS } from '../../iconConfig'

const store = useMonitorStore()
const opencodeSchema = ref<OpenCodeSchemaStatus | null>(null)
const deepseekHarnessStatus = ref<DeepSeekHarnessScanStatus | null>(null)
const deepseekHarnessRoot = ref('')
const deepseekHarnessSaveError = ref(false)
const deepseekHarnessSaving = ref(false)
const qoderExpanded = ref(false)

watch(() => store.settings.deepseekHarnessSessionRoot, value => {
  deepseekHarnessRoot.value = value || ''
}, { immediate: true })

const deepseekHarnessStatusKey = computed(() => {
  const code = deepseekHarnessStatus.value?.errorCode
  if (code === 'deepseek_harness_format_unsupported') return 'settings.localScanDeepSeekHarnessFormatUnsupported'
  if (code === 'deepseek_harness_root_not_absolute') return 'settings.localScanDeepSeekHarnessInvalidPath'
  if (code) return 'settings.localScanDeepSeekHarnessUnavailable'
  return deepseekHarnessStatus.value?.sessionCount
    ? 'settings.localScanDeepSeekHarnessFound'
    : 'settings.localScanDeepSeekHarnessNotFound'
})

const loadDeepSeekHarnessStatus = async () => {
  try {
    deepseekHarnessStatus.value = await getDeepSeekHarnessScanStatus()
  } catch {
    deepseekHarnessStatus.value = { root: null, sessionCount: 0, errorCode: 'deepseek_harness_status_failed' }
  }
}

const saveDeepSeekHarnessRoot = async () => {
  const next = deepseekHarnessRoot.value.trim() || null
  if (next === store.settings.deepseekHarnessSessionRoot) return
  store.settings.deepseekHarnessSessionRoot = next
  deepseekHarnessSaveError.value = false
  deepseekHarnessSaving.value = true
  try {
    await store.saveSettings()
    await loadDeepSeekHarnessStatus()
    void store.refreshUsage().catch(() => {})
  } catch {
    await store.loadSettings()
    deepseekHarnessRoot.value = store.settings.deepseekHarnessSessionRoot || ''
    deepseekHarnessSaveError.value = true
  } finally {
    deepseekHarnessSaving.value = false
  }
}

const qoderSources = [
  { icon: TOOL_LOBE_ICONS.qoder_cli, labelKey: 'settings.localScanQoderCli', pathKey: 'settings.localScanQoderCliPath' },
  { icon: TOOL_LOBE_ICONS.qoder_ide, labelKey: 'settings.localScanQoderIde', pathKey: 'settings.localScanQoderIdePath' },
  { icon: TOOL_LOBE_ICONS.qoder_ide_cn, labelKey: 'settings.localScanQoderIdeCn', pathKey: 'settings.localScanQoderIdeCnPath' },
  { icon: TOOL_LOBE_ICONS.qoder_work, labelKey: 'settings.localScanQoderWork', pathKey: 'settings.localScanQoderWorkPath' },
  { icon: TOOL_LOBE_ICONS.qoder_work_cn, labelKey: 'settings.localScanQoderWorkCn', pathKey: 'settings.localScanQoderWorkCnPath' },
] as const

const loadOpenCodeSchemaStatus = async () => {
  try {
    opencodeSchema.value = await getOpenCodeSchemaStatus()
  } catch {
    // 静默失败
  }
}

onMounted(() => {
  loadOpenCodeSchemaStatus()
  loadDeepSeekHarnessStatus()
})

function compactPath(path: string | null | undefined): string {
  if (!path) return ''
  return path.replace(/^\/Users\/[^/]+/, '~')
}
</script>

<template>
  <div class="py-2.5 px-4">
    <div class="mb-1 text-[12px] font-medium text-gray-600 dark:text-gray-300">{{ t(store.settings.locale, 'settings.localScanTitle') }}</div>
    <div class="mb-2 text-[10px] leading-relaxed text-gray-400">{{ t(store.settings.locale, 'settings.localScanDesc') }}</div>
    <div class="space-y-1.5">

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.claude_code" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanClaudeCode') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanClaudeCodePath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.codex" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanCodex') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanCodexPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.deepseek_harness" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0 flex-1">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanDeepSeekHarness') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ compactPath(deepseekHarnessStatus?.root) || t(store.settings.locale, 'settings.localScanDeepSeekHarnessPath') }}</div>
            <div v-if="deepseekHarnessStatus" aria-live="polite" class="mt-1 text-[10px] leading-tight" :class="deepseekHarnessStatus.errorCode ? 'text-amber-600 dark:text-amber-400' : 'text-gray-500 dark:text-gray-400'">
              {{ t(store.settings.locale, deepseekHarnessStatusKey, { count: deepseekHarnessStatus.sessionCount }) }}
            </div>
            <div class="mt-1 text-[10px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanDeepSeekHarnessUsageNote') }}</div>
            <label class="mt-1.5 block text-[10px] text-gray-600 dark:text-gray-300" for="deepseek-harness-root">{{ t(store.settings.locale, 'settings.localScanDeepSeekHarnessRootLabel') }}</label>
            <input
              id="deepseek-harness-root"
              v-model="deepseekHarnessRoot"
              type="text"
              :disabled="deepseekHarnessSaving"
              :aria-busy="deepseekHarnessSaving"
              class="mt-0.5 min-h-8 w-full min-w-0 rounded border border-gray-200 bg-white px-2 py-1 font-mono text-[10.5px] text-gray-700 outline-none focus:border-[var(--theme-accent-primary)] disabled:opacity-50 dark:border-neutral-700 dark:bg-neutral-900 dark:text-gray-200"
              :placeholder="t(store.settings.locale, 'settings.localScanDeepSeekHarnessRootPlaceholder')"
              @change="saveDeepSeekHarnessRoot"
            >
            <div v-if="deepseekHarnessSaving" class="mt-1 text-[10px] text-gray-500 dark:text-gray-400">{{ t(store.settings.locale, 'common.saving') }}</div>
            <div v-if="deepseekHarnessSaveError" role="alert" class="mt-1 text-[10px] text-red-600 dark:text-red-400">{{ t(store.settings.locale, 'settings.localScanDeepSeekHarnessSaveFailed') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.openclaw" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanOpenClaw') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanOpenClawPath') }}</div>
          </div>
        </div>
      </div>

      <div
        class="rounded-lg border px-2.5 py-1.5"
        :class="opencodeSchema?.dbFound && !opencodeSchema.schemaCompatible
          ? 'border-amber-200 bg-amber-50 dark:border-amber-800 dark:bg-amber-950/30'
          : 'border-gray-100 bg-white dark:border-neutral-800 dark:bg-neutral-950'"
      >
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.opencode" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-1.5">
              <span class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanOpenCode') }}</span>
              <span
                v-if="opencodeSchema?.dbFound && !opencodeSchema.schemaCompatible"
                class="rounded px-1 py-px text-[9px] font-medium bg-amber-100 text-amber-700 dark:bg-amber-900/50 dark:text-amber-300"
              >{{ t(store.settings.locale, 'settings.localScanSchemaIncompatibleBadge') }}</span>
              <span
                v-else-if="opencodeSchema?.dbFound && opencodeSchema.compatibilityMode === 'message_only'"
                class="rounded px-1 py-px text-[9px] font-medium bg-sky-100 text-sky-700 dark:bg-sky-900/50 dark:text-sky-300"
              >{{ t(store.settings.locale, 'settings.localScanMessageOnlyBadge') }}</span>
            </div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">
              {{ compactPath(opencodeSchema?.dbPath) || t(store.settings.locale, 'settings.localScanOpenCodePath') }}
            </div>
            <div
              v-if="opencodeSchema?.persistedCompatibilityMode && opencodeSchema.persistedCompatibilityMode !== opencodeSchema.compatibilityMode"
              class="mt-1 text-[9px] leading-relaxed text-gray-400 dark:text-gray-500"
            >
              {{ t(store.settings.locale, 'settings.localScanSchemaRefreshing') }}
            </div>
            <div
              v-if="opencodeSchema?.dbFound && opencodeSchema.compatibilityMode === 'message_only'"
              class="mt-1 text-[9px] leading-relaxed text-sky-600 dark:text-sky-400"
            >
              {{ t(store.settings.locale, 'settings.localScanMessageOnlyWarning') }}
            </div>
            <div
              v-if="opencodeSchema?.messageIdConflict?.hasConflict"
              class="mt-1 text-[9px] leading-relaxed text-amber-600 dark:text-amber-400"
            >
              {{ t(store.settings.locale, 'settings.localScanMessageIdConflictWarning') }}
              <template v-if="opencodeSchema.messageIdConflict.conflictCount > 0">
                {{ t(store.settings.locale, 'settings.localScanMessageIdConflictCount').replace('{count}', String(opencodeSchema.messageIdConflict.conflictCount)) }}
              </template>
            </div>
            <div
              v-if="opencodeSchema?.dbFound && !opencodeSchema.schemaCompatible"
              class="mt-1 text-[9px] leading-relaxed text-amber-600 dark:text-amber-400"
            >
              {{ t(store.settings.locale, 'settings.localScanSchemaWarning') }}
              <template v-if="opencodeSchema.incompatibilityReason">
                <br>
                <span class="opacity-75">{{ opencodeSchema.incompatibilityReason }}</span>
              </template>
            </div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start justify-between gap-2">
          <div class="flex min-w-0 items-start gap-2">
            <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
              <LobeIcon :slug="TOOL_LOBE_ICONS.qoder_ide" :size="15" @error="() => {}" />
            </div>
            <div class="min-w-0">
              <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanQoder') }}</div>
              <div class="mt-0.5 min-w-0 truncate text-[9px] leading-tight text-gray-400 dark:text-gray-500">
                {{ t(store.settings.locale, 'settings.localScanQoderSummary') }}
              </div>
            </div>
          </div>
          <button
            type="button"
            class="shrink-0 text-[9px] font-medium text-[var(--theme-accent-primary)]"
            @click="qoderExpanded = !qoderExpanded"
          >
            {{ qoderExpanded ? t(store.settings.locale, 'common.hide') : t(store.settings.locale, 'common.view') }}
          </button>
        </div>
        <div
          v-if="qoderExpanded"
          class="mt-1.5 space-y-1.5 border-t border-gray-100 pt-1.5 dark:border-neutral-800/60"
        >
          <div
            v-for="source in qoderSources"
            :key="source.labelKey"
            class="flex items-start gap-2 rounded-md bg-gray-50/70 px-2 py-1.5 dark:bg-neutral-900/70"
          >
            <div class="flex h-6 w-6 shrink-0 items-center justify-center rounded-md bg-white dark:bg-neutral-800">
              <LobeIcon :slug="source.icon" :size="13" @error="() => {}" />
            </div>
            <div class="min-w-0">
              <div class="text-[10px] font-medium leading-none text-gray-700 dark:text-gray-200">
                {{ t(store.settings.locale, source.labelKey) }}
              </div>
              <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">
                {{ t(store.settings.locale, source.pathKey) }}
              </div>
            </div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.gemini" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanGemini') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanGeminiPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.antigravity" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanAntigravity') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanAntigravityPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.cursor" :size="15" class="dark:invert" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanCursor') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanCursorPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.cline" :size="15" class="dark:invert" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanCline') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanClinePath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon slug="githubcopilot" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanCopilot') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanCopilotPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.hermes" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanHermes') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanHermesPath') }}</div>
          </div>
        </div>
      </div>

      <div class="rounded-lg border border-gray-100 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
        <div class="flex items-start gap-2">
          <div class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-gray-50 dark:bg-neutral-800">
            <LobeIcon :slug="TOOL_LOBE_ICONS.pi" :size="15" @error="() => {}" />
          </div>
          <div class="min-w-0">
            <div class="text-[10.5px] font-medium leading-none text-gray-700 dark:text-gray-200">{{ t(store.settings.locale, 'settings.localScanPi') }}</div>
            <div class="mt-0.5 break-all font-mono text-[9px] leading-tight text-gray-400 dark:text-gray-500">{{ t(store.settings.locale, 'settings.localScanPiPath') }}</div>
          </div>
        </div>
      </div>

    </div>
  </div>
</template>
