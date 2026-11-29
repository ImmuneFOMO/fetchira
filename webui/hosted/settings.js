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
    status.textContent = 'Enter your provider key here. This link permits saving credentials once.';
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
  }
});
