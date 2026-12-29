import { beforeEach, describe, expect, it, vi } from 'vitest'

const checkMock = vi.fn()
const invokeMock = vi.fn()
const isTauriMock = vi.fn()

vi.mock('@tauri-apps/plugin-updater', () => ({
  check: (...args: unknown[]) => checkMock(...args),
}))

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}))

vi.mock('@/lib/config', () => ({
  isTauri: () => isTauriMock(),
}))

import {
  checkForUpdate,
  checking,
  updateAvailable,
  updateError,
  updateNotes,
  updateVersion,
} from './useUpdater'

describe('useUpdater', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    isTauriMock.mockReturnValue(true)
    checking.value = false
    updateAvailable.value = false
    updateVersion.value = ''
    updateNotes.value = ''
    updateError.value = ''
  })

  it('uses local engine proxy with timeout when engine is running', async () => {
    invokeMock.mockResolvedValue({ engine_running: true })
    checkMock.mockResolvedValue({ version: '0.3.69', body: 'notes' })

    await checkForUpdate()

    expect(checkMock).toHaveBeenCalledTimes(1)
    expect(checkMock).toHaveBeenCalledWith({
      proxy: 'http://127.0.0.1:18900',
      timeout: 15_000,
    })
    expect(updateAvailable.value).toBe(true)
    expect(updateVersion.value).toBe('0.3.69')
    expect(updateNotes.value).toBe('notes')
    expect(updateError.value).toBe('')
  })

  it('falls back to direct check with timeout when engine proxy check fails', async () => {
    invokeMock.mockResolvedValue({ engine_running: true })
    checkMock
      .mockRejectedValueOnce(new Error('proxy connection refused'))
      .mockResolvedValueOnce({ version: '0.3.69', body: 'direct ok' })

    await checkForUpdate()

    expect(checkMock).toHaveBeenCalledTimes(2)
    expect(checkMock).toHaveBeenNthCalledWith(1, {
      proxy: 'http://127.0.0.1:18900',
      timeout: 15_000,
    })
    expect(checkMock).toHaveBeenNthCalledWith(2, {
      timeout: 15_000,
    })
    expect(updateAvailable.value).toBe(true)
    expect(updateVersion.value).toBe('0.3.69')
    expect(updateError.value).toBe('')
  })

  it('checks directly with timeout when engine is stopped', async () => {
    invokeMock.mockResolvedValue({ engine_running: false })
    checkMock.mockResolvedValue(null)

    await checkForUpdate()

    expect(checkMock).toHaveBeenCalledTimes(1)
    expect(checkMock).toHaveBeenCalledWith({ timeout: 15_000 })
    expect(updateAvailable.value).toBe(false)
    expect(updateError.value).toBe('')
  })

  it('records error when both proxy and direct checks fail', async () => {
    invokeMock.mockResolvedValue({ engine_running: true })
    checkMock
      .mockRejectedValueOnce(new Error('proxy failed'))
      .mockRejectedValueOnce(new Error('direct failed'))

    await checkForUpdate()

    expect(checkMock).toHaveBeenCalledTimes(2)
    expect(updateAvailable.value).toBe(false)
    expect(updateError.value).toContain('direct failed')
  })
})
