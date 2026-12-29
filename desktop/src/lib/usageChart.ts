/**
 * 用量统计图表纯函数工具：格式化、字节单位、本地日期 key、极简单柱（CF橙黄）用量图模型构建。
 * 抽离自 DashboardView.vue 以便单元测试。
 */

export interface NiceScale {
  step: number
  max: number
  ticks: number[]
}

/**
 * nice-number 刻度：按最大值自动选 1/2/5×10^n 步长，保证不同量级下刻度可读。
 */
export function niceScale(max: number, tickCount = 4, integerOnly = false): NiceScale {
  if (!Number.isFinite(max) || max <= 0) {
    return { step: 1, max: tickCount, ticks: Array.from({ length: tickCount + 1 }, (_, i) => i) }
  }
  const raw = max / tickCount
  const mag = 10 ** Math.floor(Math.log10(raw))
  const norm = raw / mag
  let step = (norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 5 ? 5 : 10) * mag
  if (integerOnly && step < 1) step = 1
  const n = Math.ceil(max / step)
  return { step, max: n * step, ticks: Array.from({ length: n + 1 }, (_, i) => i * step) }
}

/** 去掉 toFixed 后的多余尾零：1.0 -> "1"，1.5 -> "1.5" */
function trimNum(v: number): string {
  return `${parseFloat(v.toFixed(1))}`
}

/** 刻度文案：大数值缩写为 k / M */
export function formatCount(v: number): string {
  if (v >= 1e6) return `${trimNum(v / 1e6)}M`
  if (v >= 1e3) return `${trimNum(v / 1e3)}k`
  return trimNum(v)
}

export interface ByteUnit {
  div: number
  suffix: string
}

/** 字节单位：按最大值动态选 B/KB/MB/GB，超出 GB 仍按 GB 显示 */
export function byteUnit(maxBytes: number): ByteUnit {
  if (maxBytes < 1024) return { div: 1, suffix: 'B' }
  if (maxBytes < 1024 ** 2) return { div: 1024, suffix: 'KB' }
  if (maxBytes < 1024 ** 3) return { div: 1024 ** 2, suffix: 'MB' }
  return { div: 1024 ** 3, suffix: 'GB' }
}

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`
  if (n < 1024 ** 2) return `${(n / 1024).toFixed(1)} KB`
  if (n < 1024 ** 3) return `${(n / 1024 ** 2).toFixed(1)} MB`
  return `${(n / 1024 ** 3).toFixed(2)} GB`
}

/** 本地时区 YYYY-MM-DD（与 weekDays 拼桶口径一致，勿用 toISOString 的 UTC 日） */
export function localDateKey(d: Date): string {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
}

/** 本地时区 YYYY-MM-DD HH:00（用于 24 小时维度分桶） */
export function localHourKey(d: Date): string {
  const date = localDateKey(d)
  const hour = String(d.getHours()).padStart(2, '0')
  return `${date} ${hour}:00`
}

export interface MergedUsageBar {
  x: number
  y: number
  w: number
  h: number
  bytes: number
  reqs: number
  title: string
}

export interface MergedUsageDay {
  label: string
  x: number
  isToday: boolean
}

export interface MergedUsageChartModel {
  W: number
  H: number
  T: number
  B: number
  baselineY: number
  bars: MergedUsageBar[]
  days: MergedUsageDay[]
  maxBytes: number
}

export interface MergedUsageItem {
  date: string
  label: string
  cfReq: number
  vReq: number
  cfBytes: number
  vBytes: number
  rnReq?: number
  rnBytes?: number
  upstreamReq?: number
  upstreamBytes?: number
}

/** 首页用量柱图默认最小量程（1 MB），避免极小 KB 拨测/保活流量被放大为满格柱状 */
export const USAGE_CHART_MIN_SCALE_BYTES = 1024 * 1024

/**
 * 构建极简单柱（经典 CF 橙黄色）用量图模型（支持 7 日与 24 小时等不同维度）
 */
export function buildMergedUsageChart(
  items: MergedUsageItem[],
  W = 320,
  H = 72,
  minScaleBytes = 1,
): MergedUsageChartModel {
  const T = 6 // 顶部微边距
  const B = 16 // 底部日期文字空间
  const ph = H - T - B
  const baselineY = T + ph // 严格基准线（柱底与波形底部）

  const totals = items.map((d) => ({
    ...d,
    totalBytes: d.cfBytes + d.vBytes + (d.rnBytes ?? 0) + (d.upstreamBytes ?? 0),
    totalReqs: d.cfReq + d.vReq + (d.rnReq ?? 0) + (d.upstreamReq ?? 0),
  }))

  const floor = Number.isFinite(minScaleBytes) && minScaleBytes > 0 ? minScaleBytes : 1
  const maxBytes = Math.max(floor, ...totals.map((d) => d.totalBytes))
  const n = Math.max(1, items.length)

  // 区分 7 日与 24 小时排版：项数多于 7 时紧凑排列，居中显示
  const isHourly = n > 7
  const barW = isHourly ? 6 : 8
  const dayGap = isHourly ? 4 : 10
  const totalSpan = n * barW + (n - 1) * dayGap
  const startX = Math.max(4, (W - totalSpan) / 2)

  const bars: MergedUsageBar[] = []
  const dayLabels: MergedUsageDay[] = []

  totals.forEach((d, i) => {
    const barX = startX + i * (barW + dayGap)
    const cx = barX + barW / 2
    const isToday = i === items.length - 1

    const barH = d.totalBytes > 0 ? Math.max(2, (d.totalBytes / maxBytes) * ph) : 0

    const details: string[] = []
    if (d.cfReq > 0 || d.cfBytes > 0) details.push(`CF: ${d.cfReq} 次 · ${formatBytes(d.cfBytes)}`)
    if (d.vReq > 0 || d.vBytes > 0) details.push(`Vercel: ${d.vReq} 次 · ${formatBytes(d.vBytes)}`)
    if ((d.rnReq ?? 0) > 0 || (d.rnBytes ?? 0) > 0) details.push(`VPS: ${d.rnReq ?? 0} 次 · ${formatBytes(d.rnBytes ?? 0)}`)
    if ((d.upstreamReq ?? 0) > 0 || (d.upstreamBytes ?? 0) > 0) details.push(`Upstream: ${d.upstreamReq ?? 0} 次 · ${formatBytes(d.upstreamBytes ?? 0)}`)
    const detailStr = details.length > 0 ? ` (${details.join(' · ')})` : ''

    bars.push({
      x: barX,
      y: baselineY - barH,
      w: barW,
      h: barH,
      bytes: d.totalBytes,
      reqs: d.totalReqs,
      title: `${d.date}\n总用量: ${formatBytes(d.totalBytes)}\n调用次数: ${d.totalReqs} 次${detailStr}`,
    })

    // 对于 7 天模式，最后一项默认显示“今天”；对于 24 小时模式，最后一项若无 label 则显示“现在”；空 label 则跳过
    let label = d.label
    if (isToday) {
      if (isHourly) {
        label = label || '现在'
      } else {
        label = label === '今天' || !label || /^\d+$/.test(label) ? '今天' : label
      }
    }

    if (label && label.trim() !== '') {
      dayLabels.push({
        label,
        x: cx,
        isToday,
      })
    }
  })

  return {
    W,
    H,
    T,
    B,
    baselineY,
    bars,
    days: dayLabels,
    maxBytes,
  }
}

/**
 * 计算配额/用量进度条 CSS 宽度百分比：
 * - 0 或非法值严格返回 "0%"（不强制渲染 1% 假进度）
 * - (0, 1) 的极小正用量保底 "1%" 以保持可见
 * - >= 100 截断为 "100%"
 */
export function quotaBarWidth(percent: number): string {
  if (!Number.isFinite(percent) || percent <= 0) return '0%'
  const clamped = Math.min(100, Math.max(1, percent))
  return `${parseFloat(clamped.toFixed(2))}%`
}
