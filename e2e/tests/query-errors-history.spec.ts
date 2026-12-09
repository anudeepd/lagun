/**
 * E2E: Query failures are visible, recovery works, and the query log can load
 * an executed statement back into the editor.
 */
import { openSessionQueryTab, runShortcut, test, expect } from '../fixtures'

const selectAll = process.platform === 'darwin' ? 'Meta+A' : 'Control+A'

test('shows a query error and keeps the next query working', async ({ page, sessionId }) => {
  await page.goto('/')
  await openSessionQueryTab(page, 'E2E Test Session')

  const editor = page.locator('.cm-content')
  await editor.click()
  await editor.pressSequentially('SELECT * FROM e2e_test.no_such_table')
  await page.keyboard.press(runShortcut)

  const error = page.getByRole('alert').filter({ hasText: 'Query failed' })
  await expect(error).toBeVisible({ timeout: 10_000 })
  await expect(error).toContainText('no_such_table')

  await editor.click()
  await page.keyboard.press(selectAll)
  await editor.pressSequentially('SELECT 42 AS answer')
  await page.keyboard.press(runShortcut)

  await expect(page.locator('.ag-cell', { hasText: '42' })).toBeVisible({ timeout: 10_000 })
})

test('loads an executed statement from the query log back into the editor', async ({ page, sessionId }) => {
  await page.goto('/')
  await openSessionQueryTab(page, 'E2E Test Session')

  const editor = page.locator('.cm-content')
  await editor.click()
  await editor.pressSequentially('SELECT 7 AS seven')
  await page.keyboard.press(runShortcut)
  await expect(page.locator('.ag-cell', { hasText: '7' })).toBeVisible({ timeout: 10_000 })

  await page.getByRole('button', { name: /^Query Log\b/ }).click()
  const entry = page.getByRole('cell', { name: /SELECT 7 AS seven/ })
  await expect(entry).toBeVisible()
  await page.getByRole('button', { name: 'Load into editor' }).last().click()
  await expect(editor).toContainText('SELECT 7 AS seven')
})
