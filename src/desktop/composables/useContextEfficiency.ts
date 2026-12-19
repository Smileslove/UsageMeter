import { computed, type Ref } from 'vue'
import type { ModelPricingConfig, RequestRecord, StatisticsSummary } from '../../types'

export type ContextBucketId = 'lt20k' | 'b20k_50k' | 'b50k_100k' | 'gte100k'

export interface ContextSizeBucket {
  id: ContextBucketId
  requestCount: number
  requestSharePct: number
  cost: number
  costSharePct: number
  avgContextTokens: number
}

export interface SessionEfficiencyRow {
  sessionId: string
  projectName: string
  tool: string
  primaryModel: string
  requestCount: number
  totalCost: number
  totalOutputTokens: number
  maxContextTokens: number
  avgContextTokens: number
  cacheHitRatePct: number | null
  costPer1kOutput: number | null
}

export type EfficiencyDiagnosticKind =
  | 'heavy_context_cost'
  | 'low_cache_reuse'
  | 'high_io_ratio'
  | 'healthy'

export interface EfficiencyDiagnostic {
  kind: EfficiencyDiagnosticKind
  severity: 'warn' | 'info' | 'good'
  params: Record<string, string | number>
}

export interface ContextEfficiencyMetrics {
  sampleRequests: number
  totalCost: number
  totalInputTokens: number
  totalOutputTokens: number
  totalCacheCreateTokens: number
  totalCacheReadTokens: number
  totalContextTokens: number
  /** 缓存命中率：cacheRead / (input + cacheCreate + cacheRead) * 100 */
  cacheHitRatePct: number | null
  /** 缓存读写比：cacheRead / cacheCreate */
  cacheReadWriteRatio: number | null
  /** 估算通过缓存读取省下的费用（USD） */
  estimatedCacheSavings: number
  /** 估算因缓存写入溢价多付的费用（USD） */
  estimatedCacheWritePremium: number
  /** 缓存净收益 = estimatedCacheSavings - estimatedCacheWritePremium */
  estimatedNetCacheSavings: number
  /** 每千输出 Token 成本（USD / 1K output） */
  costPer1kOutput: number | null
  /** 上下文/输出 Token 比率 */
  contextToOutputRatio: number | null
  /** >= 100K 上下文请求占比 (%) */
  heavyContextRequestSharePct: number
  /** >= 100K 上下文费用占比 (%) */
  heavyContextCostSharePct: number
  /** 上下文分桶 */
  buckets: ContextSizeBucket[]
  /** 费用/效率排行会话（最多 8 条） */
  topSessions: SessionEfficiencyRow[]
  /** 规则诊断建议 */
  diagnostics: EfficiencyDiagnostic[]
}

const CONTEXT_BUCKET_DEFS: Array<{ id: ContextBucketId; min: number; max: number }> = [
  { id: 'lt20k', min: 0, max: 20_000 },
  { id: 'b20k_50k', min: 20_000, max: 50_000 },
  { id: 'b50k_100k', min: 50_000, max: 100_000 },
  { id: 'gte100k', min: 100_000, max: Number.POSITIVE_INFINITY },
]

function findPricingForModel(model: string, pricings: readonly ModelPricingConfig[]): ModelPricingConfig | null {
  const needle = model.trim().toLowerCase()
  if (!needle || pricings.length === 0) return null
  const exact = pricings.find(p => p.modelId.trim().toLowerCase() === needle)
  if (exact) return exact
  return (
    pricings.find(p => {
      const candidate = p.modelId.trim().toLowerCase()
      return candidate.length > 0 && (needle.includes(candidate) || candidate.includes(needle))
    }) ?? null
  )
}

function estimateRecordCacheImpact(
  record: RequestRecord,
  pricings: readonly ModelPricingConfig[]
): { savings: number; writePremium: number } {
  const cacheRead = Math.max(0, record.cacheReadTokens || 0)
  const cacheCreate = Math.max(0, record.cacheCreateTokens || 0)
  if (cacheRead === 0 && cacheCreate === 0) return { savings: 0, writePremium: 0 }

  const pricing = findPricingForModel(record.model || '', pricings)
  if (pricing && pricing.inputPrice > 0) {
    const inputPerTok = pricing.inputPrice / 1_000_000
    const readPerTok = (pricing.cacheReadPrice ?? pricing.inputPrice * 0.1) / 1_000_000
    const writePerTok = (pricing.cacheWritePrice ?? pricing.inputPrice * 1.25) / 1_000_000
    const savings = Math.max(0, (inputPerTok - readPerTok) * cacheRead)
    const writePremium = Math.max(0, (writePerTok - inputPerTok) * cacheCreate)
    return { savings, writePremium }
  }

  // 无精确价格表时，从本条请求的实际估算费用反推等效输入单价（保守系数：output≈4×input, cacheWrite≈1.25×input, cacheRead≈0.1×input）
  const cost = Math.max(0, record.estimatedCost || 0)
  if (cost <= 0) return { savings: 0, writePremium: 0 }
  const input = Math.max(0, record.inputTokens || 0)
  const output = Math.max(0, record.outputTokens || 0)
  const weightedInputEquiv = input + cacheCreate * 1.25 + cacheRead * 0.1 + output * 4.0
  if (weightedInputEquiv <= 0) return { savings: 0, writePremium: 0 }
  const impliedInputPerTok = cost / weightedInputEquiv
  return {
    savings: impliedInputPerTok * 0.9 * cacheRead,
    writePremium: impliedInputPerTok * 0.25 * cacheCreate,
  }
}

/**
 * 纯函数：根据请求明细（及可选的全窗口摘要与定价表）计算上下文效率与隐性成本诊断指标。
 */
export function computeContextEfficiency(
  records: readonly RequestRecord[],
  summary: StatisticsSummary | null,
  pricings: readonly ModelPricingConfig[]
): ContextEfficiencyMetrics {
  const bucketAcc = new Map<
    ContextBucketId,
    { count: number; cost: number; contextSum: number }
  >()
  for (const def of CONTEXT_BUCKET_DEFS) {
    bucketAcc.set(def.id, { count: 0, cost: 0, contextSum: 0 })
  }

  let reqInput = 0
  let reqOutput = 0
  let reqCacheCreate = 0
  let reqCacheRead = 0
  let reqCost = 0
  let estimatedCacheSavings = 0
  let estimatedCacheWritePremium = 0

  const sessionMap = new Map<
    string,
    {
      sessionId: string
      projectName: string
      tool: string
      modelCosts: Map<string, number>
      requestCount: number
      totalCost: number
      totalOutput: number
      totalContext: number
      totalCacheRead: number
      maxContext: number
    }
  >()

  for (const r of records) {
    const input = Math.max(0, r.inputTokens || 0)
    const output = Math.max(0, r.outputTokens || 0)
    const cacheCreate = Math.max(0, r.cacheCreateTokens || 0)
    const cacheRead = Math.max(0, r.cacheReadTokens || 0)
    const context = input + cacheCreate + cacheRead
    const cost = Number.isFinite(r.estimatedCost) && r.estimatedCost > 0 ? r.estimatedCost : 0

    reqInput += input
    reqOutput += output
    reqCacheCreate += cacheCreate
    reqCacheRead += cacheRead
    reqCost += cost

    const impact = estimateRecordCacheImpact(r, pricings)
    estimatedCacheSavings += impact.savings
    estimatedCacheWritePremium += impact.writePremium

    const bucketDef =
      CONTEXT_BUCKET_DEFS.find(def => context >= def.min && context < def.max) ??
      CONTEXT_BUCKET_DEFS[CONTEXT_BUCKET_DEFS.length - 1]
    const acc = bucketAcc.get(bucketDef.id)!
    acc.count += 1
    acc.cost += cost
    acc.contextSum += context

    const sid = r.sessionId?.trim() || r.requestKey || 'unknown'
    let sess = sessionMap.get(sid)
    if (!sess) {
      sess = {
        sessionId: sid,
        projectName: r.projectName?.trim() || '',
        tool: r.tool || '',
        modelCosts: new Map(),
        requestCount: 0,
        totalCost: 0,
        totalOutput: 0,
        totalContext: 0,
        totalCacheRead: 0,
        maxContext: 0,
      }
      sessionMap.set(sid, sess)
    }
    if (!sess.projectName && r.projectName?.trim()) {
      sess.projectName = r.projectName.trim()
    }
    sess.requestCount += 1
    sess.totalCost += cost
    sess.totalOutput += output
    sess.totalContext += context
    sess.totalCacheRead += cacheRead
    sess.maxContext = Math.max(sess.maxContext, context)
    const modelName = r.model?.trim() || 'unknown'
    sess.modelCosts.set(modelName, (sess.modelCosts.get(modelName) ?? 0) + cost + 1e-9)
  }

  // 若请求样本为空但 summary 有总量，回退到 summary 计算顶层指标
  const hasRecords = records.length > 0
  const totalInputTokens = hasRecords ? reqInput : Math.max(0, summary?.totals?.inputTokens ?? 0)
  const totalOutputTokens = hasRecords ? reqOutput : Math.max(0, summary?.totals?.outputTokens ?? 0)
  const totalCacheCreateTokens = hasRecords ? reqCacheCreate : Math.max(0, summary?.totals?.cacheCreateTokens ?? 0)
  const totalCacheReadTokens = hasRecords ? reqCacheRead : Math.max(0, summary?.totals?.cacheReadTokens ?? 0)
  const totalCost = hasRecords ? reqCost : Math.max(0, summary?.totals?.cost ?? 0)
  const totalContextTokens = totalInputTokens + totalCacheCreateTokens + totalCacheReadTokens

  const cacheHitRatePct =
    totalContextTokens > 0 ? (totalCacheReadTokens / totalContextTokens) * 100 : null
  const cacheReadWriteRatio =
    totalCacheCreateTokens > 0 ? totalCacheReadTokens / totalCacheCreateTokens : null
  const costPer1kOutput =
    totalOutputTokens > 0 ? totalCost / (totalOutputTokens / 1000) : null
  const contextToOutputRatio =
    totalOutputTokens > 0 && totalContextTokens > 0
      ? totalContextTokens / totalOutputTokens
      : null

  const sampleCount = records.length
  const buckets: ContextSizeBucket[] = CONTEXT_BUCKET_DEFS.map(def => {
    const acc = bucketAcc.get(def.id)!
    return {
      id: def.id,
      requestCount: acc.count,
      requestSharePct: sampleCount > 0 ? (acc.count / sampleCount) * 100 : 0,
      cost: acc.cost,
      costSharePct: reqCost > 0 ? (acc.cost / reqCost) * 100 : 0,
      avgContextTokens: acc.count > 0 ? Math.round(acc.contextSum / acc.count) : 0,
    }
  })

  const heavyBucket = buckets.find(b => b.id === 'gte100k')!
  const heavyContextRequestSharePct = heavyBucket.requestSharePct
  const heavyContextCostSharePct = heavyBucket.costSharePct

  const topSessions: SessionEfficiencyRow[] = [...sessionMap.values()]
    .map(sess => {
      let primaryModel = 'unknown'
      let maxModelWeight = -1
      for (const [m, w] of sess.modelCosts.entries()) {
        if (w > maxModelWeight) {
          maxModelWeight = w
          primaryModel = m
        }
      }
      return {
        sessionId: sess.sessionId,
        projectName: sess.projectName,
        tool: sess.tool,
        primaryModel,
        requestCount: sess.requestCount,
        totalCost: sess.totalCost,
        totalOutputTokens: sess.totalOutput,
        maxContextTokens: sess.maxContext,
        avgContextTokens: sess.requestCount > 0 ? Math.round(sess.totalContext / sess.requestCount) : 0,
        cacheHitRatePct:
          sess.totalContext > 0 ? (sess.totalCacheRead / sess.totalContext) * 100 : null,
        costPer1kOutput:
          sess.totalOutput > 0 ? sess.totalCost / (sess.totalOutput / 1000) : null,
      }
    })
    .sort((a, b) => b.totalCost - a.totalCost || b.maxContextTokens - a.maxContextTokens)
    .slice(0, 8)

  const diagnostics: EfficiencyDiagnostic[] = []
  if (sampleCount >= 5) {
    if (heavyContextCostSharePct >= 40) {
      diagnostics.push({
        kind: 'heavy_context_cost',
        severity: 'warn',
        params: {
          reqPct: Math.round(heavyContextRequestSharePct),
          costPct: Math.round(heavyContextCostSharePct),
        },
      })
    }
    if (totalCacheCreateTokens >= 10_000 && cacheReadWriteRatio != null && cacheReadWriteRatio < 2.0) {
      diagnostics.push({
        kind: 'low_cache_reuse',
        severity: 'warn',
        params: {
          ratio: cacheReadWriteRatio.toFixed(1),
        },
      })
    }
    if (contextToOutputRatio != null && contextToOutputRatio >= 120) {
      diagnostics.push({
        kind: 'high_io_ratio',
        severity: 'info',
        params: {
          ratio: Math.round(contextToOutputRatio),
        },
      })
    }
    if (diagnostics.length === 0) {
      diagnostics.push({
        kind: 'healthy',
        severity: 'good',
        params: {
          hitPct: cacheHitRatePct != null ? Math.round(cacheHitRatePct) : 0,
        },
      })
    }
  }

  return {
    sampleRequests: sampleCount,
    totalCost,
    totalInputTokens,
    totalOutputTokens,
    totalCacheCreateTokens,
    totalCacheReadTokens,
    totalContextTokens,
    cacheHitRatePct,
    cacheReadWriteRatio,
    estimatedCacheSavings,
    estimatedCacheWritePremium,
    estimatedNetCacheSavings: estimatedCacheSavings - estimatedCacheWritePremium,
    costPer1kOutput,
    contextToOutputRatio,
    heavyContextRequestSharePct,
    heavyContextCostSharePct,
    buckets,
    topSessions,
    diagnostics,
  }
}

export function useContextEfficiency(
  records: Ref<RequestRecord[]>,
  summary: Ref<StatisticsSummary | null>,
  pricings: Ref<ModelPricingConfig[]>
) {
  return computed(() => computeContextEfficiency(records.value, summary.value, pricings.value))
}
