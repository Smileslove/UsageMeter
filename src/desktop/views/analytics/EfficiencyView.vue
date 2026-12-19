<script setup lang="ts">
/**
 * 分析页 - 上下文效率与隐性成本诊断视图：
 * 围绕「为什么贵」提供纯本地、零侵入的成本与上下文效率诊断：
 * - 缓存命中率 & 读写复用比（cacheRead / cacheCreate）
 * - 缓存净省费用估算（读取节省 vs 写入溢价）
 * - 单位产出成本（每千输出 Token 费用 & 上下文/输出比）
 * - 上下文体积分桶（<20K / 20K–50K / 50K–100K / >=100K 的请求与费用占比）
 * - 规则型诊断提示条与高消耗/大上下文会话排行
 */
import { computed, onMounted, ref, watch } from 'vue'
import { AlertTriangle, ArrowRight, CheckCircle2, Coins, Cpu, Database, Info, Layers, Sparkles } from 'lucide-vue-next'
import { useMonitorStore } from '../../../stores/monitor'
import { useDesktopNavigationStore } from '../../stores/desktopNavigation'
import { useDesktopAnalyticsStore } from '../../stores/desktopAnalytics'
import { useContextEfficiency, type ContextBucketId } from '../../composables/useContextEfficiency'
import { queryRecentRequestRecords } from '../../../stores/sessionQueries'
import { t } from '../../../i18n'
import { formatCost, formatRate, formatRequestCount, formatTokenValue } from '../../../utils/format'
import { formatModelDisplayName } from '../../../utils/modelDisplay'
import type { RequestRecord } from '../../../types'

const store = useMonitorStore()
const nav = useDesktopNavigationStore()
const analytics = useDesktopAnalyticsStore()
const locale = computed(() => store.settings.locale)

const RECORD_MAX = 300
const RECORD_PAGE = 30
const rawRecords = ref<RequestRecord[]>([])
const loading = ref(false)
let loadSeq = 0

async function loadRecords() {
  const seq = ++loadSeq
  loading.value = true
  try {
    const fetched: RequestRecord[] = []
    for (let offset = 0; offset < RECORD_MAX; offset += RECORD_PAGE) {
      const batch = await queryRecentRequestRecords(store.settings, null, RECORD_PAGE, offset)
      if (seq !== loadSeq) return
      fetched.push(...batch)
      if (batch.length < RECORD_PAGE) break
    }
    if (seq === loadSeq) {
      rawRecords.value = fetched
    }
  } catch (error) {
    if (seq === loadSeq) {
      console.error('Failed to load context efficiency request records:', error)
    }
  } finally {
    if (seq === loadSeq) {
      loading.value = false
    }
  }
}

onMounted(loadRecords)

watch(
  () => [store.settings.clientTools.activeToolFilter, store.settings.sourceAware.activeSourceFilter],
  () => void loadRecords()
)

const filteredRecords = computed(() => {
  const models = analytics.analyticsModelFilter
  const projects = analytics.analyticsProjectFilter
  if (models.length === 0 && projects.length === 0) return rawRecords.value
  const modelSet = new Set(models)
  const projectSet = new Set(projects)
  return rawRecords.value.filter(r => {
    if (modelSet.size > 0 && !modelSet.has(r.model)) return false
    if (projectSet.size > 0 && !projectSet.has(r.projectName || '')) return false
    return true
  })
})

const summaryRef = computed(() => store.statisticsSummary)
const pricingsRef = computed(() => store.settings.modelPricing.pricings)
const metrics = useContextEfficiency(filteredRecords, summaryRef, pricingsRef)

const bucketLabels: Record<ContextBucketId, string> = {
  lt20k: '< 20K',
  b20k_50k: '20K – 50K',
  b50k_100k: '50K – 100K',
  gte100k: '≥ 100K',
}

function fmtUsd(value: number, decimals = 3): string {
  return formatCost(value, store.settings.currency, decimals)
}

function diagnosticMessageKey(kind: string): string {
  switch (kind) {
    case 'heavy_context_cost':
      return 'desktop.analytics.effDiagHeavyContext'
    case 'low_cache_reuse':
      return 'desktop.analytics.effDiagLowCacheReuse'
    case 'high_io_ratio':
      return 'desktop.analytics.effDiagHighIoRatio'
    default:
      return 'desktop.analytics.effDiagHealthy'
  }
}

function openRequestsPage() {
  nav.navigate('requests')
}
</script>

<template>
  <div class="flex flex-col gap-5">
    <!-- 顶部 KPI 卡（4 项核心效率指标） -->
    <div class="rounded-lg border border-[var(--theme-border-default)] p-4" style="background: var(--theme-surface-gradient)">
      <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
        <h3 class="flex items-center gap-1.5 text-[15px] font-semibold text-[var(--theme-text-secondary)]">
          <Sparkles :size="14" class="shrink-0" aria-hidden="true" />
          {{ t(locale, 'desktop.analytics.effTitle') }}
        </h3>
        <span
          v-if="metrics.sampleRequests > 0"
          class="rounded-full border border-[var(--theme-border-default)] px-2 py-0.5 text-xs text-[var(--theme-text-tertiary)]"
        >
          {{ t(locale, 'desktop.analytics.perfSampleScope', { count: formatRequestCount(metrics.sampleRequests) }) }}
        </span>
      </div>

      <div class="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <!-- 1. 缓存命中率 & 读写复用比 -->
        <div class="rounded-lg border border-[var(--theme-border-subtle)] px-4 py-3">
          <p class="flex items-center gap-1 text-xs font-medium text-[var(--theme-text-tertiary)]">
            <Database :size="12" aria-hidden="true" />
            {{ t(locale, 'desktop.analytics.effCacheHitRate') }}
          </p>
          <p class="mt-1 font-mono text-lg font-bold text-[var(--theme-text-primary)]">
            {{ metrics.cacheHitRatePct != null ? `${formatRate(metrics.cacheHitRatePct)}%` : '—' }}
          </p>
          <p class="mt-0.5 text-xs text-[var(--theme-text-quaternary)]">
            <template v-if="metrics.cacheReadWriteRatio != null">
              {{ t(locale, 'desktop.analytics.effCacheReuseRatio', { ratio: metrics.cacheReadWriteRatio.toFixed(1) }) }}
            </template>
            <template v-else>
              {{ formatTokenValue(metrics.totalCacheReadTokens) }}
            </template>
          </p>
        </div>

        <!-- 2. 缓存净省费用估算 -->
        <div class="rounded-lg border border-[var(--theme-border-subtle)] px-4 py-3">
          <p class="flex items-center gap-1 text-xs font-medium text-[var(--theme-text-tertiary)]">
            <Coins :size="12" aria-hidden="true" />
            {{ t(locale, 'desktop.analytics.effNetCacheSavings') }}
          </p>
          <p
            class="mt-1 font-mono text-lg font-bold"
            :class="
              metrics.estimatedNetCacheSavings >= 0
                ? 'text-emerald-600 dark:text-emerald-400'
                : 'text-amber-600 dark:text-amber-400'
            "
          >
            {{ metrics.sampleRequests > 0 ? fmtUsd(metrics.estimatedNetCacheSavings, 2) : '—' }}
          </p>
          <p class="mt-0.5 text-xs text-[var(--theme-text-quaternary)]">
            {{ t(locale, 'desktop.analytics.effCacheWritePremium', { cost: fmtUsd(metrics.estimatedCacheWritePremium, 2) }) }}
          </p>
        </div>

        <!-- 3. 单位产出成本 -->
        <div class="rounded-lg border border-[var(--theme-border-subtle)] px-4 py-3">
          <p class="flex items-center gap-1 text-xs font-medium text-[var(--theme-text-tertiary)]">
            <Cpu :size="12" aria-hidden="true" />
            {{ t(locale, 'desktop.analytics.effCostPer1kOutput') }}
          </p>
          <p class="mt-1 font-mono text-lg font-bold text-[var(--theme-text-primary)]">
            {{ metrics.costPer1kOutput != null ? fmtUsd(metrics.costPer1kOutput, 3) : '—' }}
          </p>
          <p class="mt-0.5 text-xs text-[var(--theme-text-quaternary)]">
            <template v-if="metrics.contextToOutputRatio != null">
              {{ t(locale, 'desktop.analytics.effIoRatio', { ratio: Math.round(metrics.contextToOutputRatio) }) }}
            </template>
            <template v-else>—</template>
          </p>
        </div>

        <!-- 4. 重度上下文 (>=100K) 占比 -->
        <div class="rounded-lg border border-[var(--theme-border-subtle)] px-4 py-3">
          <p class="flex items-center gap-1 text-xs font-medium text-[var(--theme-text-tertiary)]">
            <Layers :size="12" aria-hidden="true" />
            {{ t(locale, 'desktop.analytics.effHeavyContextShare') }}
          </p>
          <p
            class="mt-1 font-mono text-lg font-bold"
            :class="
              metrics.heavyContextCostSharePct >= 40
                ? 'text-amber-600 dark:text-amber-400'
                : 'text-[var(--theme-text-primary)]'
            "
          >
            {{ metrics.sampleRequests > 0 ? `${formatRate(metrics.heavyContextCostSharePct)}%` : '—' }}
          </p>
          <p class="mt-0.5 text-xs text-[var(--theme-text-quaternary)]">
            {{ t(locale, 'desktop.analytics.effHeavyContextReqPct', { pct: formatRate(metrics.heavyContextRequestSharePct) }) }}
          </p>
        </div>
      </div>

      <!-- 规则型诊断提示条 -->
      <div v-if="metrics.diagnostics.length > 0" class="mt-3 flex flex-col gap-1.5">
        <div
          v-for="diag in metrics.diagnostics"
          :key="diag.kind"
          class="flex items-start gap-2 rounded-md border px-3 py-2 text-xs leading-relaxed"
          :class="
            diag.severity === 'warn'
              ? 'border-amber-200 bg-amber-50/70 text-amber-800 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200'
              : diag.severity === 'good'
                ? 'border-emerald-200 bg-emerald-50/70 text-emerald-800 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-200'
                : 'border-[var(--theme-border-subtle)] bg-[var(--theme-surface-muted)] text-[var(--theme-text-secondary)]'
          "
        >
          <AlertTriangle v-if="diag.severity === 'warn'" :size="14" class="mt-0.5 shrink-0" aria-hidden="true" />
          <CheckCircle2 v-else-if="diag.severity === 'good'" :size="14" class="mt-0.5 shrink-0" aria-hidden="true" />
          <Info v-else :size="14" class="mt-0.5 shrink-0" aria-hidden="true" />
          <span>{{ t(locale, diagnosticMessageKey(diag.kind), diag.params) }}</span>
        </div>
      </div>
    </div>

    <!-- 上下文体积分桶分布 -->
    <div class="rounded-lg border border-[var(--theme-border-default)] p-4" style="background: var(--theme-surface-gradient)">
      <div class="mb-3 flex items-center justify-between gap-2">
        <h3 class="flex items-center gap-1.5 text-sm font-semibold text-[var(--theme-text-secondary)]">
          <Layers :size="14" class="shrink-0" aria-hidden="true" />
          {{ t(locale, 'desktop.analytics.effBucketTitle') }}
        </h3>
        <span class="text-xs text-[var(--theme-text-quaternary)]">
          {{ t(locale, 'desktop.analytics.effBucketSubtitle') }}
        </span>
      </div>

      <div v-if="loading && metrics.sampleRequests === 0" class="py-6 text-center text-xs text-[var(--theme-text-tertiary)]">
        {{ t(locale, 'common.loading') }}
      </div>
      <div v-else-if="metrics.sampleRequests === 0" class="py-6 text-center text-xs text-[var(--theme-text-tertiary)]">
        {{ t(locale, 'common.noData') }}
      </div>
      <div v-else class="flex flex-col gap-3">
        <div
          v-for="bucket in metrics.buckets"
          :key="bucket.id"
          class="grid grid-cols-[88px_1fr_auto] items-center gap-3 text-xs"
        >
          <span
            class="font-mono font-medium"
            :class="bucket.id === 'gte100k' ? 'text-amber-600 dark:text-amber-400' : 'text-[var(--theme-text-secondary)]'"
          >
            {{ bucketLabels[bucket.id] }}
          </span>
          <div class="flex flex-col gap-1">
            <div class="h-2 w-full overflow-hidden rounded-full bg-[var(--theme-surface-muted)]">
              <div
                class="h-full rounded-full transition-all duration-300"
                :class="bucket.id === 'gte100k' ? 'bg-amber-500' : 'bg-[var(--theme-accent-primary)]'"
                :style="{ width: `${Math.min(100, Math.max(bucket.costSharePct, bucket.requestCount > 0 ? 2 : 0))}%` }"
              />
            </div>
            <div class="flex items-center justify-between text-[11px] text-[var(--theme-text-quaternary)]">
              <span>{{ formatRequestCount(bucket.requestCount) }} ({{ formatRate(bucket.requestSharePct) }}%)</span>
              <span>{{ t(locale, 'desktop.analytics.effBucketCostShare', { pct: formatRate(bucket.costSharePct) }) }}</span>
            </div>
          </div>
          <span class="min-w-[68px] text-right font-mono font-semibold text-[var(--theme-text-primary)]">
            {{ fmtUsd(bucket.cost, 2) }}
          </span>
        </div>
      </div>
    </div>

    <!-- 高消耗 / 大上下文会话排行 -->
    <div class="rounded-lg border border-[var(--theme-border-default)] p-4" style="background: var(--theme-surface-gradient)">
      <div class="mb-3 flex items-center justify-between gap-2">
        <h3 class="text-sm font-semibold text-[var(--theme-text-secondary)]">
          {{ t(locale, 'desktop.analytics.effTopSessionsTitle') }}
        </h3>
        <button
          type="button"
          class="inline-flex items-center gap-1 rounded-md border border-[var(--theme-border-default)] px-2 py-1 text-xs text-[var(--theme-text-secondary)] transition-colors hover:text-[var(--theme-text-primary)]"
          @click="openRequestsPage"
        >
          <span>{{ t(locale, 'desktop.analytics.effOpenRequests') }}</span>
          <ArrowRight :size="12" aria-hidden="true" />
        </button>
      </div>

      <div v-if="metrics.topSessions.length === 0" class="py-6 text-center text-xs text-[var(--theme-text-tertiary)]">
        {{ t(locale, 'common.noData') }}
      </div>
      <div v-else class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead>
            <tr class="border-b border-[var(--theme-border-subtle)] text-[11px] text-[var(--theme-text-quaternary)]">
              <th class="pb-2 pr-3 font-medium">{{ t(locale, 'desktop.analytics.effColProject') }}</th>
              <th class="pb-2 pr-3 font-medium">{{ t(locale, 'desktop.analytics.effColModel') }}</th>
              <th class="pb-2 pr-3 text-right font-medium">{{ t(locale, 'desktop.analytics.effColReqs') }}</th>
              <th class="pb-2 pr-3 text-right font-medium">{{ t(locale, 'desktop.analytics.effColMaxCtx') }}</th>
              <th class="pb-2 pr-3 text-right font-medium">{{ t(locale, 'desktop.analytics.effColCacheHit') }}</th>
              <th class="pb-2 pr-3 text-right font-medium">{{ t(locale, 'desktop.analytics.effColCostPer1k') }}</th>
              <th class="pb-2 text-right font-medium">{{ t(locale, 'desktop.analytics.effColCost') }}</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-[var(--theme-border-subtle)]">
            <tr
              v-for="row in metrics.topSessions"
              :key="row.sessionId"
              class="hover:bg-[var(--theme-surface-muted)]/50"
            >
              <td class="max-w-[180px] truncate py-2 pr-3 font-medium text-[var(--theme-text-primary)]" :title="row.sessionId">
                {{ row.projectName || row.sessionId.slice(0, 14) }}
              </td>
              <td class="max-w-[160px] truncate py-2 pr-3 text-[var(--theme-text-secondary)]">
                {{ formatModelDisplayName(row.primaryModel, row.tool, locale, store.settings.clientTools.profiles) }}
              </td>
              <td class="py-2 pr-3 text-right font-mono text-[var(--theme-text-secondary)]">
                {{ formatRequestCount(row.requestCount) }}
              </td>
              <td
                class="py-2 pr-3 text-right font-mono"
                :class="row.maxContextTokens >= 100_000 ? 'font-semibold text-amber-600 dark:text-amber-400' : 'text-[var(--theme-text-secondary)]'"
              >
                {{ formatTokenValue(row.maxContextTokens) }}
              </td>
              <td class="py-2 pr-3 text-right font-mono text-[var(--theme-text-secondary)]">
                {{ row.cacheHitRatePct != null ? `${formatRate(row.cacheHitRatePct)}%` : '—' }}
              </td>
              <td class="py-2 pr-3 text-right font-mono text-[var(--theme-text-secondary)]">
                {{ row.costPer1kOutput != null ? fmtUsd(row.costPer1kOutput, 3) : '—' }}
              </td>
              <td class="py-2 text-right font-mono font-semibold text-[var(--theme-text-primary)]">
                {{ fmtUsd(row.totalCost, 2) }}
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
  </div>
</template>
