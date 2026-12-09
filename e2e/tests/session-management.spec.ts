/**
 * E2E: Edit and delete a saved connection from the sidebar.
 */
import { test, expect } from '../fixtures'

function sessionButton(page: import('@playwright/test').Page, name: string) {
  return page.locator('button', {
    has: page.locator('span.text-xs.truncate', { hasText: name }),
  })
}

test('renames a connection and then deletes it', async ({ page, sessionId }) => {
  await page.goto('/')
  const original = sessionButton(page, 'E2E Test Session')
  await original.click()
  await original.hover()

  const row = original.locator('xpath=ancestor::div[1]')
  await row.getByRole('button', { name: 'Actions for E2E Test Session' }).click()
  await row.getByRole('menuitem', { name: 'Edit', exact: true }).click()

  const editDialog = page.getByRole('dialog', { name: 'Edit Connection' })
  await editDialog.getByLabel('Connection Name').fill('Renamed E2E')
  await editDialog.getByRole('button', { name: 'Save', exact: true }).click()
  await expect(editDialog).toBeHidden({ timeout: 10_000 })

  const renamed = sessionButton(page, 'Renamed E2E')
  await expect(renamed).toBeVisible()
  await renamed.click()
  await renamed.hover()
  const renamedRow = renamed.locator('xpath=ancestor::div[1]')
  await renamedRow.getByRole('button', { name: 'Actions for Renamed E2E' }).click()
  await renamedRow.getByRole('menuitem', { name: 'Delete', exact: true }).click()

  const deleteDialog = page.getByRole('alertdialog', { name: 'Delete Connection' })
  await expect(deleteDialog).toBeVisible()
  await deleteDialog.getByRole('button', { name: 'Delete', exact: true }).click()
  await expect(deleteDialog).toBeHidden({ timeout: 10_000 })
  await expect(sessionButton(page, 'Renamed E2E')).toHaveCount(0)

  const sessions = await page.request.get('/api/v1/sessions')
  const body = (await sessions.json()) as Array<{ id: string }>
  expect(body.some(session => session.id === sessionId)).toBe(false)
})
