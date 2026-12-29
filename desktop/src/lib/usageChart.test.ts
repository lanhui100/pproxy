import { describe, expect, it } from 'vitest'
import {
  buildMergedUsageChart,
  byteUnit,
  formatBytes,
  formatCount,
  localDateKey,
  localHourKey,
  niceScale,
  quotaBarWidth,
  USAGE_CHART_MIN_SCALE_BYTES,
} from './usageChart'

describe('niceScale', () => {
  it('max<=0 / NaN / Infinity 回落到 0..tickCount', () => {
    for (const bad of [0, -5, NaN, Infinity, -Infinity]) {
      const s = niceScale(bad, 4)
      expect(s.ticks).toEqual([0, 1, 2, 3, 4])
      expect(s.max).toBe(4)
    }
  })

  it('max 恰等于 step 整数倍时不多进一格', () => {
    expect(niceScale(8, 4).ticks).toEqual([0, 2, 4, 6, 8])
    expect(niceScale(10, 5).ticks).toEqual([0, 2, 4, 6, 8, 10])
  })

  it('小数值 max 允许小数步长（非 integerOnly）', () => {
    const s = niceScale(2, 4)
    expect(s.step).toBe(0.5)
    expect(s.max).toBeGreaterThanOrEqual(2)
  })

  it('integerOnly 强制整数步长，不出现 0.5 次', () => {
    const s = niceScale(2, 4, true)
    expect(s.step).toBe(1)
    expect(s.ticks.every((t) => Number.isInteger(t))).toBe(true)
    expect(s.max).toBeGreaterThanOrEqual(2)
  })
})

describe('formatCount', () => {
  it('边界：999 / 1000 / 1500 / 1e6 / 2.5e6', () => {
    expect(formatCount(999)).toBe('999')
    expect(formatCount(1000)).toBe('1k')
    expect(formatCount(1500)).toBe('1.5k')
    expect(formatCount(1e6)).toBe('1M')
    expect(formatCount(2.5e6)).toBe('2.5M')
  })
})

describe('byteUnit', () => {
  it('按量级选 B/KB/MB/GB', () => {
    expect(byteUnit(512).suffix).toBe('B')
    expect(byteUnit(2048).suffix).toBe('KB')
    expect(byteUnit(5 * 1024 ** 2).suffix).toBe('MB')
    expect(byteUnit(3 * 1024 ** 3).suffix).toBe('GB')
    expect(byteUnit(1024 ** 4).suffix).toBe('GB')
  })
})

describe('formatBytes', () => {
  it('格式化字节大小', () => {
    expect(formatBytes(500)).toBe('500 B')
    expect(formatBytes(2048)).toBe('2.0 KB')
    expect(formatBytes(5 * 1024 * 1024)).toBe('5.0 MB')
    expect(formatBytes(1.5 * 1024 * 1024 * 1024)).toBe('1.50 GB')
  })
})

describe('localDateKey', () => {
  it('使用本地时区年月日，补齐前导零', () => {
    const d = new Date(2025, 0, 5, 2, 30) // 本地 2025-01-05 02:30
    expect(localDateKey(d)).toBe('2025-01-05')
  })
})

describe('localHourKey', () => {
  it('使用本地时区年月日加小时，补齐前导零', () => {
    const d = new Date(2025, 0, 5, 9, 30) // 本地 2025-01-05 09:30
    expect(localHourKey(d)).toBe('2025-01-05 09:00')
  })
})

describe('buildMergedUsageChart', () => {
  it('生成单根经典用量柱模型（7天维度）', () => {
    const days = [
      { date: '2026-08-25', label: '25', cfReq: 10, vReq: 5, cfBytes: 1000, vBytes: 500 },
      { date: '2026-08-26', label: '26', cfReq: 20, vReq: 8, cfBytes: 2000, vBytes: 800 },
      { date: '2026-08-27', label: '27', cfReq: 30, vReq: 12, cfBytes: 4000, vBytes: 1200 },
    ]
    const m = buildMergedUsageChart(days, 320, 72)
    expect(m.bars.length).toBe(3) // 3 days -> 3 single bars
    expect(m.days.length).toBe(3)
    expect(m.days[0].label).toBe('25')
    expect(m.days[2].label).toBe('今天')
    expect(m.days[2].isToday).toBe(true)
    expect(m.maxBytes).toBe(5200) // 4000 + 1200
    expect(m.bars[2].bytes).toBe(5200)
    expect(m.bars[2].title).toContain('总用量: 5.1 KB')
    expect(m.bars[2].title).toContain('调用次数: 42 次')
    expect(m.bars[2].title).toContain('CF: 30 次 · 3.9 KB')
    expect(m.bars[2].title).toContain('Vercel: 12 次 · 1.2 KB')
    expect(m.baselineY).toBe(56) // 6 + (72 - 6 - 16)
  })

  it('支持全出口统计（含 VPS 与 Upstream）汇总与标题格式化', () => {
    const days = [
      {
        date: '2026-08-27',
        label: '27',
        cfReq: 10,
        vReq: 5,
        cfBytes: 1000,
        vBytes: 500,
        rnReq: 20,
        rnBytes: 3000,
        upstreamReq: 2,
        upstreamBytes: 500,
      },
    ]
    const m = buildMergedUsageChart(days, 320, 72)
    expect(m.bars.length).toBe(1)
    expect(m.bars[0].bytes).toBe(5000)
    expect(m.bars[0].reqs).toBe(37)
    expect(m.bars[0].title).toContain('总用量: 4.9 KB')
    expect(m.bars[0].title).toContain('调用次数: 37 次')
    expect(m.bars[0].title).toContain('VPS: 20 次 · 2.9 KB')
    expect(m.bars[0].title).toContain('Upstream: 2 次 · 500 B')
  })

  it('生成 24 小时维度模型，抽样 label 仅包含非空项', () => {
    const hours = Array.from({ length: 24 }, (_, i) => {
      const h = String(i).padStart(2, '0')
      // 仅每 6 小时及最后一小时显示 label
      const label = i === 23 ? '现在' : i % 6 === 0 ? `${h}:00` : ''
      return {
        date: `2026-08-31 ${h}:00`,
        label,
        cfReq: i * 2,
        vReq: i,
        cfBytes: i * 1000,
        vBytes: i * 500,
      }
    })
    const m = buildMergedUsageChart(hours, 320, 72)
    expect(m.bars.length).toBe(24)
    // 00:00, 06:00, 12:00, 18:00, 现在 -> 共 5 个标签
    expect(m.days.length).toBe(5)
    expect(m.days[0].label).toBe('00:00')
    expect(m.days[4].label).toBe('现在')
    expect(m.days[4].isToday).toBe(true)
    expect(m.bars[23].bytes).toBe(23 * 1500)
    // 柱宽适应 24 根柱紧凑居中
    expect(m.bars[0].w).toBeLessThanOrEqual(6)
  })

  it('应用最小量程地板避免极小 KB 流量被放大成满格柱', () => {
    const tiny = [
      { date: '2026-08-31', label: '今天', cfReq: 1, vReq: 0, cfBytes: 5 * 1024, vBytes: 0 },
    ]
    const m = buildMergedUsageChart(tiny, 320, 72, USAGE_CHART_MIN_SCALE_BYTES)
    expect(m.maxBytes).toBe(USAGE_CHART_MIN_SCALE_BYTES)
    // 5 KB / 1 MB * 50 < 1 -> 按最小可见高度 2px 渲染，而非 50px 满格
    expect(m.bars[0].h).toBe(2)

    const big = [
      { date: '2026-08-31', label: '今天', cfReq: 10, vReq: 0, cfBytes: 4 * 1024 * 1024, vBytes: 0 },
    ]
    const mBig = buildMergedUsageChart(big, 320, 72, USAGE_CHART_MIN_SCALE_BYTES)
    expect(mBig.maxBytes).toBe(4 * 1024 * 1024)
    expect(mBig.bars[0].h).toBe(50)
  })
})


describe('quotaBarWidth', () => {
  it('0 / -0 / 负值 / NaN / ±Infinity 严格返回 0%，极小正值保底 1%，超 100 截断为 100%', () => {
    expect(quotaBarWidth(0)).toBe('0%')
    expect(quotaBarWidth(-0)).toBe('0%')
    expect(quotaBarWidth(-5)).toBe('0%')
    expect(quotaBarWidth(NaN)).toBe('0%')
    expect(quotaBarWidth(Infinity)).toBe('0%')
    expect(quotaBarWidth(-Infinity)).toBe('0%')
    expect(quotaBarWidth(1e-9)).toBe('1%')
    expect(quotaBarWidth(0.04)).toBe('1%')
    expect(quotaBarWidth(0.5)).toBe('1%')
    expect(quotaBarWidth(0.999)).toBe('1%')
    expect(quotaBarWidth(1)).toBe('1%')
    expect(quotaBarWidth(12.5)).toBe('12.5%')
    expect(quotaBarWidth(99.99)).toBe('99.99%')
    expect(quotaBarWidth(100)).toBe('100%')
    expect(quotaBarWidth(150)).toBe('100%')
  })
})
