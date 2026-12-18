// Browser-only interactions. The CLI and the server share discovery and search.
const byId = id => document.getElementById(id)
const search = byId('filter')
const small = matchMedia('(max-width: 820px)')
const showSidebar = open => document.body.classList.toggle('toggled', open === small.matches)

byId('toggle').onclick = () => document.body.classList.toggle('toggled')
document.querySelector('main').addEventListener('click', event => {
  if (small.matches && document.body.classList.contains('toggled')) {
    showSidebar(false)
    event.preventDefault()
    event.stopPropagation()
  }
}, true)

document.addEventListener('keydown', event => {
  if (event.key === 'Escape') {
    if (search.value) {
      search.value = ''
      search.dispatchEvent(new Event('input', { bubbles: true }))
    } else {
      search.blur()
      if (small.matches) showSidebar(false)
    }
  }
  if (event.key === '/' && !event.target.matches('input:not([type=checkbox], [type=radio]), select, textarea, [contenteditable]')) {
    event.preventDefault()
    showSidebar(true)
    search.focus()
    search.select()
  }
})
document.querySelector('a[aria-current]')?.scrollIntoView({block: 'nearest'})

function size(phone) {
  byId('preview').classList.toggle('phone', phone)
  byId('desktop').setAttribute('aria-pressed', !phone)
  byId('mobile').setAttribute('aria-pressed', phone)
}
if (byId('preview')) {
  byId('desktop').onclick = () => size(false)
  byId('mobile').onclick = () => size(true)
  size(false)
}

// The server supplies a canonical permalink after each edit. Do not copy
// the previous arguments during the debounce or while a patch is in flight.
const form = byId('preview-form')
const result = byId('result')
function updateSharing() {
  const share = byId('share')
  share.disabled = !result.dataset.link || result.ariaBusy === 'true'
  share.title = result.dataset.link ? 'Copy a link including edits' : 'This draft has no shareable link'
}
if (result) {
  updateSharing()
  new MutationObserver(updateSharing).observe(result, {attributeFilter: ['data-link', 'aria-busy']})
}
form?.addEventListener('input', () => {
  result.setAttribute('aria-busy', 'true')
})

// Keep focus and incomplete literal text while the server patches the preview.
// Match ordered occurrences by name, including stable clause row IDs.
function showProblems() {
  for (const control of form.querySelectorAll('[aria-invalid]')) {
    control.setCustomValidity('')
    control.removeAttribute('aria-invalid')
    control.removeAttribute('aria-describedby')
  }
  for (const note of form.querySelectorAll('.nu-error')) note.remove()
  for (const issue of byId('result').querySelectorAll('[data-field]')) {
    const field = [...form.querySelectorAll('.nu-field')].find(f => f.dataset.key === issue.dataset.field)
    if (!field) continue
    const inputs = field.querySelectorAll('[name][data-present=true]')
    const control = inputs[issue.dataset.index] ?? field.querySelector('[name], .nu-add')
    if (!control) continue
    const note = document.createElement('span')
    note.className = 'nu-error'
    note.id = 'error-' + (control.id || issue.dataset.field)
    note.textContent = issue.querySelector('span').textContent
    control.setCustomValidity(note.textContent)
    control.setAttribute('aria-invalid', 'true')
    control.setAttribute('aria-describedby', note.id)
    const container = control.closest('.nu-input') ?? field.querySelector('.nu-list')
    container.append(note)
  }
}
if (form) {
  showProblems()
  new MutationObserver(showProblems).observe(byId('result'), {
    childList: true, subtree: true, characterData: true, attributeFilter: ['data-field', 'data-index']
  })
}

let timeout
function notify(message) {
  byId('toast').textContent = message
  clearTimeout(timeout)
  timeout = setTimeout(() => byId('toast').textContent = '', 1800)
}

document.addEventListener('click', async event => {
  const button = event.target.closest('#copy, #share')
  if (!button) return
  const share = button.id === 'share'
  if (result.ariaBusy === 'true') return notify('Waiting for the preview')
  if (share && !result.dataset.link) return notify('This draft has no shareable link')
  const text = share ? new URL(result.dataset.link, location.href).href : byId('argv').textContent
  try {
    await navigator.clipboard.writeText(text)
    notify(share ? 'Link copied' : 'Arguments copied')
  } catch {
    window.prompt('Copy to clipboard', text)
  }
})
