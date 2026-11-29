const token = location.hash.slice(1);
const base = location.pathname.replace(/\/$/, '');
history.replaceState(null, '', base);
const status = document.getElementById('status');
const form = document.getElementById('credentials');
const provider = document.getElementById('provider');
const key = document.getElementById('key');
let csrf = '';
const open = document.getElementById('open');
async function post(path, data) {
  const response = await fetch(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrf },
    body: JSON.stringify(data),
    credentials: 'same-origin',
  });
  if (!response.ok) throw new Error('Settings link expired, already used, or rejected. Request a new link.');
  return response.json();
}
open.addEventListener('click', () => {
  open.disabled = true;
  post(`${base}/exchange`, { token }).then(data => {
    csrf = data.csrf;
    open.hidden = true;
    if (data.provider) {
      provider.value = data.provider;
      provider.disabled = true;
    }
    form.hidden = false;
    if (exportSection) exportSection.hidden = false;
    status.textContent = exportSection ? 'Save credentials or download an export. This link permits one action.' : 'Enter your provider key here. This link permits saving credentials once.';
  }).catch(error => { status.textContent = error.message; });
});
form.addEventListener('submit', async event => {
  event.preventDefault();
  form.querySelector('button').disabled = true;
  try {
    await post(`${base}/key`, { provider: provider.value, key: key.value, label: document.getElementById('label').value || null });
    status.textContent = 'Credentials saved. You can close this page.';
  } catch (error) {
    status.textContent = error.message;
  } finally {
    key.value = '';
    form.hidden = true;
    if (exportSection) exportSection.hidden = true;
  }
});
const exportSection = document.getElementById('export');
if (exportSection) {
  document.getElementById('download').addEventListener('click', event => {
    const include = document.getElementById('include-credentials').checked;
    if (!confirm(include ? 'Include provider credentials? Anyone with this archive can use them.' : 'Download your instance without provider credentials?')) return;
    event.target.disabled = true;
    const download = document.createElement('form');
    download.method = 'POST';
    download.action = `${base}/export`;
    for (const [name, value] of Object.entries({ csrf, include_credentials: String(include) })) {
      const input = document.createElement('input');
      input.type = 'hidden';
      input.name = name;
      input.value = value;
      download.appendChild(input);
    }
    document.body.appendChild(download);
    download.submit();
    download.remove();
    form.hidden = true;
    exportSection.hidden = true;
    status.textContent = 'Export requested. If rejected, verify your passkey and request a new settings link.';
  });
}
