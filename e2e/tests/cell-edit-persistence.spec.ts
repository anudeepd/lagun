/**
 * E2E: A committed cell edit survives a full page reload.
 */
import { dataGridRows, openProductsDataView, test, expect } from '../fixtures'

test('a committed cell edit is still present after reload', async ({ page, sessionId }) => {
  await openProductsDataView(page)

  const widgetRow = dataGridRows(page).filter({ hasText: 'Widget' }).first()
  const priceCell = widgetRow.locator('[col-id="price"]')
  await priceCell.dblclick()
  const cellEditor = page.locator('.ag-text-field-input')
  await cellEditor.waitFor({ state: 'visible', timeout: 5000 })
  await cellEditor.fill('77.77')
  await cellEditor.press('Enter')

  const applyButton = page.getByRole('button', { name: /^Apply \(/ })
  await expect(applyButton).toBeVisible({ timeout: 5000 })
  await applyButton.click()
  const reviewDialog = page.getByRole('dialog', { name: 'Review Staged Changes' })
  await reviewDialog.getByRole('button', { name: 'Apply Changes' }).click()
  await expect
    .poll(async () => {
      const saved = await page.request.post(`/api/v1/sessions/${sessionId}/query`, {
        data: { sql: 'SELECT price FROM e2e_test.products WHERE id = 1' },
      })
      return (await saved.json()).rows[0][0]
    }, { timeout: 10_000 })
    .toBe('77.77')

  await page.reload()
  await openProductsDataView(page)
  await expect(
    dataGridRows(page).filter({ hasText: 'Widget' }).first().locator('[col-id="price"]')
  ).toHaveText('77.77')
})
