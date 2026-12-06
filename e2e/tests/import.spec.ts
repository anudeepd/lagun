/**
 * E2E: Import a CSV through the data toolbar and see the rows land in MySQL.
 */
import { dataGridRows, openProductsDataView, test, expect } from '../fixtures'

test('imports CSV through the data tab and shows the imported rows', async ({ page, sessionId }) => {
  await openProductsDataView(page)

  await page.getByTitle('Import data').click()
  const dialog = page.getByRole('dialog')
  await expect(dialog.getByText('Import into e2e_test.products')).toBeVisible()

  await dialog.locator('input[type="file"]').setInputFiles({
    name: 'rows.csv',
    mimeType: 'text/csv',
    buffer: Buffer.from(
      'title,price\nImported Widget,11.50\n"Comma, Deluxe",12.25\n'
    ),
  })

  await dialog.getByRole('button', { name: 'Preview' }).click()
  const preview = dialog.getByRole('table', { name: 'Import preview' })
  await expect(preview).toBeVisible({ timeout: 10_000 })
  await expect(preview).toContainText('Imported Widget')
  await expect(preview).toContainText('Comma, Deluxe')

  await dialog.getByRole('button', { name: 'Import', exact: true }).click()
  await expect(dialog.getByText('Imported 2 rows via batch insert.')).toBeVisible({
    timeout: 15_000,
  })
  await dialog.getByRole('button', { name: 'Cancel' }).click()

  await expect(dataGridRows(page).filter({ hasText: 'Imported Widget' })).toBeVisible()
  await expect(dataGridRows(page).filter({ hasText: 'Comma, Deluxe' })).toBeVisible()

  const count = await page.request.post(`/api/v1/sessions/${sessionId}/query`, {
    data: { sql: 'SELECT COUNT(*) FROM e2e_test.products' },
  })
  expect((await count.json()).rows).toEqual([[5]])
})
