import { describe, expect, it } from 'vitest'
import { computeContextEfficiency } from './useContextEfficiency'
import type { ModelPricingConfig, RequestRecord } from '../../types'

function makeRecord(overrides: Partial<RequestRecord> = {}): RequestRecord {
  return {
    requestKey: 'k1',
    sessionId: 'sess-1',
    tool: 'claude_code',
    projectName: 'UsageMeter',
    timestampSec: 1770000000,
    timestampMs: 1770000000000,
    model: 'claude-sonnet-4-5',
    inputTokens: 10_000,
    outputTokens: 1_000,
    cacheCreateTokens: 5_000,
    cacheReadTokens: 85_000,
    totalTokens: 101_000,
    estimatedCost: 0.12,
    coverageOrigin: 'local_only',
    attributionMethod: 'unattributed',
    outputTokensPerSecond: null,
    ttftMs: null,
    ...overrides,
  }
}

const samplePricing: ModelPricingConfig[] = [
  {
    modelId: 'claude-sonnet-4-5',
    inputPrice: 3.0,
    outputPrice: 15.0,
    cacheWritePrice: 3.75,
    cacheReadPrice: 0.3,
    source: 'api',
    lastUpdated: 0,
  },
]

describe('computeContextEfficiency', () => {
  it('computes cache hit rate, exact pricing savings, buckets, and heavy-context share', () => {
    const records = [
      // 100K context => gte100k bucket, cost $0.12
      makeRecord({ requestKey: 'r1', sessionId: 's-heavy', inputTokens: 10_000, cacheCreateTokens: 5_000, cacheReadTokens: 85_000, outputTokens: 1_000, estimatedCost: 0.12 }),
      // 15K context => lt20k bucket, cost $0.03
      makeRecord({ requestKey: 'r2', sessionId: 's-light', inputTokens: 5_000, cacheCreateTokens: 0, cacheReadTokens: 10_000, outputTokens: 500, estimatedCost: 0.03 }),
    ]

    const result = computeContextEfficiency(records, null, samplePricing)
    expect(result.sampleRequests).toBe(2)
    // totalContext = 100k + 15k = 115k, cacheRead = 95k => 82.61%
    expect(result.cacheHitRatePct).toBeCloseTo((95_000 / 115_000) * 100, 2)
    expect(result.cacheReadWriteRatio).toBeCloseTo(95_000 / 5_000, 2)
    // savings = (3.0 - 0.3)/1M * 95_000 = 0.2565
    expect(result.estimatedCacheSavings).toBeCloseTo(0.2565, 5)
    // writePremium = (3.75 - 3.0)/1M * 5_000 = 0.00375
    expect(result.estimatedCacheWritePremium).toBeCloseTo(0.00375, 5)
    expect(result.estimatedNetCacheSavings).toBeCloseTo(0.25275, 5)
    // costPer1kOutput = 0.15 / 1.5 = 0.10
    expect(result.costPer1kOutput).toBeCloseTo(0.10, 4)
    expect(result.heavyContextRequestSharePct).toBeCloseTo(50, 2)
    expect(result.heavyContextCostSharePct).toBeCloseTo(80, 2)
    expect(result.topSessions[0].sessionId).toBe('s-heavy')
    expect(result.topSessions[0].maxContextTokens).toBe(100_000)
  })

  it('flags heavy context cost and low cache reuse diagnostics when thresholds trigger', () => {
    const records = Array.from({ length: 6 }, (_, i) =>
      makeRecord({
        requestKey: `r${i}`,
        sessionId: 's-bloat',
        inputTokens: 20_000,
        cacheCreateTokens: 60_000,
        cacheReadTokens: 40_000, // ratio = 0.67 < 2.0, totalContext = 120k >= 100k
        outputTokens: 500, // context/output = 240 >= 120
        estimatedCost: 0.4,
      })
    )

    const result = computeContextEfficiency(records, null, samplePricing)
    const kinds = result.diagnostics.map(d => d.kind)
    expect(kinds).toContain('heavy_context_cost')
    expect(kinds).toContain('low_cache_reuse')
    expect(kinds).toContain('high_io_ratio')
  })

  it('reports healthy diagnostic when context and cache reuse are balanced', () => {
    const records = Array.from({ length: 6 }, (_, i) =>
      makeRecord({
        requestKey: `h${i}`,
        inputTokens: 2_000,
        cacheCreateTokens: 2_000,
        cacheReadTokens: 20_000, // 24k context, ratio = 10x
        outputTokens: 1_000, // context/output = 24
        estimatedCost: 0.02,
      })
    )

    const result = computeContextEfficiency(records, null, samplePricing)
    expect(result.diagnostics.map(d => d.kind)).toEqual(['healthy'])
  })
})
