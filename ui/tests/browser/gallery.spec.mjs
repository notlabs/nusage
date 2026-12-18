import { test, expect } from '@playwright/test'

const examples = JSON.parse(process.env.UI_EXAMPLES)
const named = (scope, role, name) => scope.getByRole(role, { name, exact: true })
const commandLine = page => named(page, 'status', 'Command line')

async function sharedURL(page) {
  await named(page, 'button', 'Copy link').click()
  await expect(named(page, 'status', '')).toHaveText('Link copied')
  return new URL(await page.evaluate(() => navigator.clipboard.readText()))
}

test('fixture search and breadcrumbs select from the same paths without editing the open draft', async ({ page }) => {
  await page.goto('/f/subcommands/nested-defaults')
  const tree = named(page, 'navigation', 'Fixtures')
  const search = named(page, 'searchbox', 'Find a fixture')
  const crumbs = named(page, 'navigation', 'Breadcrumb')
  await named(page, 'checkbox', '--color').uncheck()
  await expect(commandLine(page)).toContainText('--no-color')
  await page.keyboard.press('/')
  await expect(search).toBeFocused()
  await search.fill('db --NO_color')
  await expect(tree.getByRole('link')).toHaveCount(5)
  await expect(named(tree, 'link', 'Nested defaults')).toHaveAttribute('aria-current', 'page')
  await search.fill('no-such-fixture')
  await expect(tree).toHaveText('No matching fixtures')
  await search.press('Escape')
  await expect(search).toHaveValue('')
  await expect(named(tree, 'link', 'Nested defaults')).toBeVisible()
  await expect(commandLine(page)).toContainText('--no-color')
  await named(crumbs, 'link', 'Subcommands').click()
  await expect(page).toHaveURL(/\/f\/subcommands$/)
  await expect(tree.getByRole('link')).toHaveCount(9)
  await search.fill('nested')
  await expect(tree.getByRole('link')).toHaveCount(2)
  await search.press('Enter')
  await expect(crumbs).toContainText('Nested defaults')
  await named(crumbs, 'link', 'All fixtures').click()
  await expect(page).toHaveURL(/\/$/)
})

test('a gallery invocation opens its requested view and the other tabs keep the draft', async ({ page }) => {
  const path = '/f/gallery/browse'
  const { expect: initial, edits: [spec] } = examples[path]
  await page.goto('/?fixture=' + initial.argv[0] + '&view=' + spec.set.view)
  await expect(named(page, 'radio', 'Spec')).toBeChecked()
  await expect(page.getByText('Assembled command tree')).toBeVisible()
  await named(page, 'radio', 'Preview').press('Space')
  await named(page, 'checkbox', '--color').uncheck()
  await expect(commandLine(page)).toContainText('--no-color')
  await named(page, 'radio', 'Case').press('Space')
  await expect(page.getByText('nested-defaults.nuon')).toBeVisible()
  await named(page, 'radio', 'Preview').press('Space')
  await expect(commandLine(page)).toContainText('--no-color')
  await named(page, 'link', 'Inspect gallery command').click()
  await expect(commandLine(page)).toHaveText(['gallery', ...initial.argv].join(' '))
  await expect(named(page, 'combobox', '<fixture>')).toHaveValue(initial.argv[0])
  await named(page, 'combobox', '--view').selectOption(spec.set.view)
  await expect(commandLine(page)).toHaveText(['gallery', ...spec.expect.argv].join(' '))
  await named(page, 'link', 'Open this selection').click()
  await expect(named(page, 'radio', 'Spec')).toBeChecked()
  await expect(page.getByText('Assembled command tree')).toBeVisible()
})

test('default, negation, explicit on and omission are distinct', async ({ page }) => {
  const path = '/f/subcommands/nested-defaults'
  const { expect: initial, edits } = examples[path]
  await page.goto(path)
  const color = named(page, 'checkbox', '--color')
  const reset = named(page, 'button', 'Use default for --color')
  async function check(expected) {
    await expect(color).toBeChecked({ checked: expected.color.checked })
    await expect(commandLine(page)).toHaveText(['mycli', ...expected.argv].join(' '))
    await expect(reset).toBeVisible({ visible: expected.color.origin === 'argv' })
  }
  await check(initial)
  for (const step of edits) {
    await test.step(step.omit ? 'Use default' : 'Set color to ' + step.set.color, async () => {
      if (step.omit) await reset.click()
      else await color.setChecked(step.set.color)
      await check(step.expect)
    })
  }
})

test('switches follow edit order even when the form puts force first', async ({ page }) => {
  const path = '/f/switches/omitted'
  await page.goto(path)
  for (const step of examples[path].edits) {
    const [[name, checked]] = Object.entries(step.set)
    await named(page, 'checkbox', '--' + name).setChecked(checked)
    await expect(commandLine(page)).toHaveText(['switches', ...step.expect.argv].join(' '))
    const url = await sharedURL(page)
    expect([...url.searchParams]).toEqual(step.expect.fields)
  }
})

test('an unrelated edit and share preserve a rejected literal', async ({ page }) => {
  const { expect: initial, edits } = examples['/f/switches/invalid-draft']
  await page.goto('/f/switches/omitted/edit?name=Alice&trace=oops')
  const trace = named(page, 'checkbox', '--trace')
  const name = named(page, 'textbox', '<name>')
  await expect(trace).toBeChecked({ indeterminate: true })
  await expect(trace).toHaveAccessibleDescription(initial.diagnostics[0])
  await name.fill(edits[0].set.name)
  const url = await sharedURL(page)
  expect([...url.searchParams]).toEqual(edits[0].expect.fields)
  await page.goto(url.href)
  await expect(name).toHaveValue(edits[0].set.name)
  await expect(trace).toBeChecked({ indeterminate: true })
  await expect(trace).toHaveAccessibleDescription(edits[0].expect.diagnostics[0])
  await expect(commandLine(page)).toHaveCount(0)
  await named(page, 'button', 'Use default for --trace').click()
  await expect(commandLine(page)).toHaveText(['switches', ...edits[1].expect.argv].join(' '))
  await expect(trace).toBeChecked()
  await expect(trace).toHaveAccessibleDescription('')
})

test('only the edited occurrence reports a type error, including after a row removal', async ({ page }) => {
  const path = '/f/rows/duplicate-layers'
  const { edits: [bad, fixed] } = examples[path]
  await page.goto(path)
  const strength = row => named(named(page, 'group', 'loras ' + row), 'textbox', '--strength')
  const key = 'loras.2.strength'
  await strength(2).fill(bad.set[key])
  await expect(strength(2)).toHaveAccessibleDescription(bad.expect.errors[key])
  await expect(strength(1)).toHaveAccessibleDescription('')
  await expect(strength(2)).toBeFocused()
  await strength(2).fill(fixed.set[key])
  await expect(commandLine(page)).toHaveText(['mix', ...fixed.expect.argv].join(' '))
  await expect(strength(2)).toHaveAccessibleDescription('')
  await named(named(page, 'group', 'loras 1'), 'button', 'Remove loras').click()
  await expect(strength(1)).toHaveValue(fixed.set[key])
  await page.getByRole('button', { name: /Add row/ }).click()
  await named(named(page, 'group', 'loras 2'), 'textbox', '<lora>').fill('cloud')
  await strength(2).fill('1.5')
  await expect(commandLine(page)).toHaveText('mix --id=dusk --strength=0.75 mist --strength=1.5 cloud')
  const url = await sharedURL(page)
  expect(url.searchParams.get(key)).toBe(fixed.set[key])
  await page.goto(url.href)
  await expect(strength(2)).toHaveValue('1.5')
  await strength(2).fill('bad')
  await expect(strength(2)).toHaveAccessibleDescription(bad.expect.errors[key])
})

for (const path of ['/f/switches/refused', '/f/switches/invalid-argument', '/f/subcommands/repeated-limit']) {
  test('preserve the original evidence for ' + path, async ({ page }) => {
    const { argv, expect: expected } = examples[path]
    await page.goto(path)
    const result = named(page, 'region', 'Original arguments')
    await expect(result).toContainText('Read-only')
    await expect(result).toContainText(expected.status)
    await expect(commandLine(page)).toContainText(argv.join(' '))
    await expect(page.getByRole('textbox')).toHaveCount(0)
    await expect(page.getByRole('checkbox')).toHaveCount(0)
    await expect(named(page, 'group', 'Original invocation')).toBeVisible()
  })
}

test('too large to share still previews, and shortening the draft restores sharing', async ({ page }) => {
  await page.goto('/f/switches/omitted')
  const share = named(page, 'button', 'Copy link')
  for (let i = 1; i <= 6; i++) {
    await page.getByRole('button', { name: /Add tag/ }).click()
    await named(named(page, 'group', 'tag ' + i), 'textbox', '--tag').fill('&'.repeat(4096))
  }
  await expect(page.getByRole('alert')).toContainText('exceeds 64 KiB')
  await expect(share).toBeDisabled()
  await expect(named(page, 'region', 'Arguments')).toContainText('Bound')
  await expect(named(page, 'button', 'Copy arguments')).toBeEnabled()
  await named(named(page, 'group', 'tag 3'), 'button', 'Remove tag').click()
  await expect(share).toBeEnabled()
  const url = await sharedURL(page)
  expect(url.searchParams.getAll('tag')).toEqual(Array(5).fill('&'.repeat(4096)))
  await page.goto(url.href)
  await expect(named(page, 'region', 'Arguments')).toContainText('Bound')
})
