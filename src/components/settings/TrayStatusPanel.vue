<script setup lang="ts">
import { computed, ref } from 'vue'
import { Check, Copy, Monitor, Terminal } from 'lucide-vue-next'
import { useMonitorStore } from '../../stores/monitor'
import { t } from '../../i18n'
import { formatCost, formatTokenValue } from '../../utils/format'
import type { TrayDisplayMode } from '../../types'

const store = useMonitorStore()
const locale = computed(() => store.settings.locale)

const currentMode = computed<TrayDisplayMode>(
  () => (store.settings.trayDisplay?.mode as TrayDisplayMode) || 'icon_only'
)
const writeStatusFile = computed<boolean>(
  () => store.settings.trayDisplay?.writeStatusFile ?? true
)

const todayWindow = computed(
  () => store.snapshot?.windows.find(w => w.window === 'today') ?? store.snapshot?.windows[0] ?? null
)

const sampleCostText = computed(() => {
  const cost = todayWindow.value?.cost ?? 0
  const displayVal = cost > 0 ? cost : 3.42
  const decimals = displayVal < 10 ? 2 : displayVal < 100 ? 1 : 0
  return formatCost(displayVal, store.settings.currency, decimals)
})

const sampleTokensText = computed(() => {
  const tokens = todayWindow.value?.tokenUsed ?? 0
  return formatTokenValue(tokens > 0 ? tokens : 1_240_000)
})

const sampleCountdownText = computed(() => {
  const secs = store.limitSurvival?.block?.remainingSeconds ?? 8100
  if (secs <= 0) return ''
  const h = Math.floor(secs / 3600)
  const m = Math.floor((secs % 3600) / 60)
  if (h > 0) return m === 0 ? `${h}h` : `${h}h${String(m).padStart(2, '0')}m`
  return `${Math.max(1, m)}m`
})

const previewTrayText = computed(() => {
  switch (currentMode.value) {
    case 'cost':
      return sampleCostText.value
    case 'tokens':
      return sampleTokensText.value
    case 'compact':
      return sampleCountdownText.value
        ? `${sampleCostText.value} · ${sampleCountdownText.value}`
        : `${sampleCostText.value} · ${sampleTokensText.value}`
    default:
      return ''
  }
})

const modeOptions = computed<Array<{ id: TrayDisplayMode; labelKey: string; preview: string }>>(() => [
  { id: 'icon_only', labelKey: 'settings.trayModeIconOnly', preview: '' },
  { id: 'cost', labelKey: 'settings.trayModeCost', preview: sampleCostText.value },
  { id: 'tokens', labelKey: 'settings.trayModeTokens', preview: sampleTokensText.value },
  {
    id: 'compact',
    labelKey: 'settings.trayModeCompact',
    preview: sampleCountdownText.value
      ? `${sampleCostText.value} · ${sampleCountdownText.value}`
      : `${sampleCostText.value} · ${sampleTokensText.value}`,
  },
])

async function selectMode(mode: TrayDisplayMode) {
  if (store.saving || currentMode.value === mode) return
  const prev = store.settings.trayDisplay
    ? { ...store.settings.trayDisplay }
    : { mode: 'icon_only' as TrayDisplayMode, writeStatusFile: true }
  store.settings.trayDisplay = { ...prev, mode }
  try {
    await store.saveSettings()
  } catch {
    store.settings.trayDisplay = prev
  }
}

async function toggleStatusFile() {
  if (store.saving) return
  const prev = store.settings.trayDisplay
    ? { ...store.settings.trayDisplay }
    : { mode: 'icon_only' as TrayDisplayMode, writeStatusFile: true }
  store.settings.trayDisplay = { ...prev, writeStatusFile: !prev.writeStatusFile }
  try {
    await store.saveSettings()
  } catch {
    store.settings.trayDisplay = prev
  }
}

type SnippetTab = 'claude' | 'tmux' | 'starship'
const activeSnippet = ref<SnippetTab>('claude')
const copied = ref(false)

const snippets: Record<SnippetTab, { label: string; hintKey: string; code: string }> = {
  claude: {
    label: 'Claude Code',
    hintKey: 'settings.traySnippetClaudeHint',
    code: `jq -r 'if .window5hRemainingFormatted then "\\u001b[36m◆\\u001b[0m \\u001b[1;32m\\(.todayCostFormatted)\\u001b[0m \\u001b[90m│\\u001b[0m \\u001b[37m\\(.todayTokensFormatted)\\u001b[0m \\u001b[90m│\\u001b[0m \\u001b[33m\\(.window5hRemainingFormatted)\\u001b[0m" else "\\u001b[36m◆\\u001b[0m \\u001b[1;32m\\(.todayCostFormatted)\\u001b[0m \\u001b[90m│\\u001b[0m \\u001b[37m\\(.todayTokensFormatted)\\u001b[0m" end' ~/.usagemeter/status.json 2>/dev/null`,
  },
  tmux: {
    label: 'tmux',
    hintKey: 'settings.traySnippetTmuxHint',
    code: `set -g status-right '#[fg=cyan]◆ #[fg=green,bold]#(jq -r .todayCostFormatted ~/.usagemeter/status.json 2>/dev/null) #[fg=colour244]│ #[fg=white]#(jq -r .todayTokensFormatted ~/.usagemeter/status.json 2>/dev/null) #[fg=yellow]#(jq -r ".window5hRemainingFormatted // empty" ~/.usagemeter/status.json 2>/dev/null)'`,
  },
  starship: {
    label: 'Starship / zsh',
    hintKey: 'settings.traySnippetStarshipHint',
    code: `[custom.usagemeter]\ncommand = "jq -r .compactText ~/.usagemeter/status.json 2>/dev/null"\nwhen = "test -f ~/.usagemeter/status.json"\nformat = "[◆ $output](bold cyan) "`,
  },
}

async function copyCurrentSnippet() {
  try {
    await navigator.clipboard.writeText(snippets[activeSnippet.value].code)
    copied.value = true
    window.setTimeout(() => {
      copied.value = false
    }, 1800)
  } catch {
    // 剪贴板不可用时静默忽略
  }
}
</script>

<template>
  <div class="mt-4 space-y-3 rounded-xl border border-[var(--theme-border-default)] p-4" style="background: var(--theme-surface-gradient)">
    <div class="flex items-start justify-between gap-3">
      <div>
        <h4 class="flex items-center gap-1.5 text-xs font-semibold text-[var(--theme-text-primary)]">
          <Monitor :size="13" class="shrink-0 text-[var(--theme-accent-primary)]" aria-hidden="true" />
          {{ t(locale, 'settings.trayStatusTitle') }}
        </h4>
        <p class="mt-0.5 text-[11px] leading-relaxed text-[var(--theme-text-quaternary)]">
          {{ t(locale, 'settings.trayStatusDesc') }}
        </p>
      </div>
    </div>

    <!-- 实时双预览：顶部菜单栏胶囊 + 终端状态栏胶囊 -->
    <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
      <!-- macOS 菜单栏预览 -->
      <div class="flex flex-col gap-1.5 rounded-lg border border-[var(--theme-border-subtle)] bg-[var(--theme-surface-muted)]/60 px-3 py-2.5">
        <span class="text-[10px] font-medium uppercase tracking-wider text-[var(--theme-text-quaternary)]">
          {{ t(locale, 'settings.trayPreviewMenuBar') }}
        </span>
        <div class="flex h-7 items-center justify-end rounded-md bg-gradient-to-r from-slate-200/80 via-slate-100/90 to-slate-200/80 px-2.5 dark:from-neutral-800/90 dark:via-neutral-900 dark:to-neutral-800/90">
          <div class="inline-flex items-center gap-1.5 rounded px-1.5 py-0.5 text-[11px] font-medium text-slate-800 dark:text-slate-100">
            <span class="inline-block h-2.5 w-2.5 rounded-full bg-gradient-to-tr from-emerald-500 to-cyan-400 shadow-sm" aria-hidden="true" />
            <span v-if="previewTrayText" class="font-mono tracking-tight tabular-nums">{{ previewTrayText }}</span>
          </div>
        </div>
      </div>

      <!-- 终端 Statusline 预览 -->
      <div class="flex flex-col gap-1.5 rounded-lg border border-[var(--theme-border-subtle)] bg-[var(--theme-surface-muted)]/60 px-3 py-2.5">
        <span class="text-[10px] font-medium uppercase tracking-wider text-[var(--theme-text-quaternary)]">
          {{ t(locale, 'settings.trayPreviewTerminal') }}
        </span>
        <div class="flex h-7 items-center rounded-md bg-[#111418] px-2.5 font-mono text-[11px] tabular-nums shadow-inner">
          <span class="text-cyan-400">◆</span>
          <span class="ml-1.5 font-semibold text-emerald-400">{{ sampleCostText }}</span>
          <span class="mx-1.5 text-neutral-600">│</span>
          <span class="text-neutral-200">{{ sampleTokensText }}</span>
          <template v-if="sampleCountdownText">
            <span class="mx-1.5 text-neutral-600">│</span>
            <span class="text-amber-300">{{ sampleCountdownText }}</span>
          </template>
        </div>
      </div>
    </div>

    <!-- 4 档紧凑菜单栏模式选择 -->
    <div class="grid grid-cols-2 gap-2 sm:grid-cols-4">
      <button
        v-for="opt in modeOptions"
        :key="opt.id"
        type="button"
        class="flex flex-col items-start gap-1 rounded-lg border px-2.5 py-2 text-left transition-all"
        :class="
          currentMode === opt.id
            ? 'border-[var(--theme-accent-primary)] bg-[var(--theme-accent-primary)]/10 text-[var(--theme-text-primary)]'
            : 'border-[var(--theme-border-subtle)] bg-[var(--theme-bg-surface)] text-[var(--theme-text-secondary)] hover:border-[var(--theme-border-default)]'
        "
        @click="selectMode(opt.id)"
      >
        <span class="text-[11px] font-semibold leading-none">{{ t(locale, opt.labelKey) }}</span>
        <span class="flex items-center gap-1 font-mono text-[10px] tabular-nums text-[var(--theme-text-quaternary)]">
          <span class="inline-block h-1.5 w-1.5 rounded-full bg-emerald-500" aria-hidden="true" />
          <span>{{ opt.preview || t(locale, 'settings.trayModeIconBadge') }}</span>
        </span>
      </button>
    </div>

    <!-- 终端 Statusline 快照开关与一键复制模板 -->
    <div class="border-t border-[var(--theme-border-subtle)] pt-3">
      <div class="flex items-center justify-between gap-3">
        <div class="min-w-0">
          <div class="flex items-center gap-1.5 text-xs font-medium text-[var(--theme-text-primary)]">
            <Terminal :size="13" class="shrink-0 text-[var(--theme-text-tertiary)]" aria-hidden="true" />
            <span>{{ t(locale, 'settings.trayStatusFileToggle') }}</span>
          </div>
          <p class="mt-0.5 font-mono text-[10px] text-[var(--theme-text-quaternary)]">
            ~/.usagemeter/status.json
          </p>
        </div>
        <button
          type="button"
          role="switch"
          :aria-checked="writeStatusFile"
          class="relative inline-flex h-5 w-9 shrink-0 cursor-pointer rounded-full border-2 border-transparent transition-colors duration-200"
          :class="writeStatusFile ? 'bg-[var(--theme-accent-primary)]' : 'bg-gray-300 dark:bg-neutral-700'"
          @click="toggleStatusFile"
        >
          <span
            class="pointer-events-none inline-block h-4 w-4 transform rounded-full bg-white shadow transition duration-200"
            :class="writeStatusFile ? 'translate-x-4' : 'translate-x-0'"
          />
        </button>
      </div>

      <div v-if="writeStatusFile" class="mt-2.5 space-y-1.5">
        <div class="flex items-center justify-between gap-2">
          <div class="inline-flex items-center gap-1 rounded-md border border-[var(--theme-border-subtle)] p-0.5">
            <button
              v-for="tab in (['claude', 'tmux', 'starship'] as const)"
              :key="tab"
              type="button"
              class="rounded px-2 py-0.5 text-[11px] font-medium transition-colors"
              :class="
                activeSnippet === tab
                  ? 'bg-[var(--theme-accent-primary)] text-[var(--theme-accent-contrast)]'
                  : 'text-[var(--theme-text-tertiary)] hover:text-[var(--theme-text-primary)]'
              "
              @click="activeSnippet = tab"
            >
              {{ snippets[tab].label }}
            </button>
          </div>

          <button
            type="button"
            class="inline-flex items-center gap-1 rounded-md border border-[var(--theme-border-default)] px-2 py-0.5 text-[11px] text-[var(--theme-text-secondary)] transition-colors hover:text-[var(--theme-text-primary)]"
            @click="copyCurrentSnippet"
          >
            <Check v-if="copied" :size="12" class="text-emerald-500" aria-hidden="true" />
            <Copy v-else :size="12" aria-hidden="true" />
            <span>{{ copied ? t(locale, 'common.copied') : t(locale, 'common.copy') }}</span>
          </button>
        </div>

        <p class="text-[10.5px] text-[var(--theme-text-quaternary)]">
          {{ t(locale, snippets[activeSnippet].hintKey) }}
        </p>
        <pre class="overflow-x-auto rounded-lg bg-[#111418] px-3 py-2 font-mono text-[10.5px] leading-relaxed text-neutral-200"><code>{{ snippets[activeSnippet].code }}</code></pre>
      </div>
    </div>
  </div>
</template>
