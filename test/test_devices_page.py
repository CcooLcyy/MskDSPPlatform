"""设备管理页面的实际脚本语法与创建、复制、凭据清理行为测试。"""
import json
from pathlib import Path
import re
import shutil
import subprocess
import unittest

PAGE = Path(__file__).resolve().parents[1] / "web" / "devices.html"


class DevicePageTests(unittest.TestCase):
    def run_scenario(self, scenario, *, region_catalog_fails=False, operator_page=False):
        path = PAGE.with_name("device-create.html") if operator_page else PAGE
        page = path.read_text(encoding="utf-8")
        script = re.search(r'<script type="module">([\s\S]*?)</script>', page).group(1)
        node = shutil.which("node")
        self.assertIsNotNone(node)
        harness = r'''
const assert = require('node:assert/strict');
const vm = require('node:vm');
const elements = new Map(), windowEvents = {}, calls = [], copied = [];
let fallbackWorks = true, fallbackCalls = 0, failReload = false, failCreate = false;
let holdCreate = false, finishCreate = null;
let failDeviceUpdate = false, holdDeviceUpdate = false, finishDeviceUpdate = null;
let duplicateSn = false;
let failGrants = false, failRegionCatalog = REGION_CATALOG_FAILS, failBatch = false;
let active = null, chosen = null;
class Element {
  constructor(id = '', tagName = '') {
    this.id = id; this.tagName = tagName; this.value = ''; this.type = '';
    this.textContent = ''; this.hidden = !!id; this.disabled = false;
    this.className = ''; this.open = false; this.scrolls = [];
    this.classList = {toggle: (name, enabled) => {this.className = enabled ? name : '';}};
    this.children = []; this.listeners = {}; this.style = {}; this.dataset = {}; this.attributes = {}; this.validity = {valid: true};
  }
  set innerHTML(value) { throw Error('禁止将动态字段写入 HTML'); }
  addEventListener(type, handler) { this.listeners[type] = handler; }
  append(...nodes) { for (const node of nodes) node.parentNode = this; this.children.push(...nodes); }
  replaceChildren(...nodes) { this.children = nodes; this.textContent = ''; }
  reset() { if (this.id === 'create-form') for (const id of ['create-name','create-sn']) element(id).value = ''; }
  showModal() { this.open = true; }
  close() { const wasOpen = this.open; this.open = false; if (wasOpen) this.listeners.close?.(); }
  click() {
    if (this.disabled) return;
    const event = {target: this, currentTarget: this};
    const checkbox = this.type === 'checkbox';
    if (checkbox) this.checked = !this.checked;
    this.listeners.click?.(event);
    if (checkbox) {
      this.listeners.input?.(event);
      this.listeners.change?.(event);
    }
  }
  scrollIntoView(options) { this.scrolls.push(options); }
  focus() { active = this; }
  reportValidity() { this.focus(); return this.validity.valid; }
  select() { chosen = this; }
  setSelectionRange() { chosen = this; }
  setAttribute(name, value) { this.attributes[name] = value; }
  querySelectorAll(selector) { return descendants(this).filter(child => child.tagName === selector); }
  querySelector(selector) {
    const name = /^\[name=([^\]]+)\]$/.exec(selector)?.[1];
    return descendants(this).find(child => child.name === name) || null;
  }
  remove() { if (this.parentNode) this.parentNode.children = this.parentNode.children.filter(child => child !== this); this.parentNode = null; }
}
const element = id => {
  if (!elements.has(id)) elements.set(id, new Element(id));
  return elements.get(id);
};
for (const match of PAGE.matchAll(/<([a-z][a-z0-9]*)\b[^>]*\bid="([^"]+)"/g)) element(match[2]).tagName = match[1];
element('create-form').hidden = false;
const descendants = root => (root.children || []).flatMap(child => [child, ...descendants(child)]);
const rowButton = (index, name) => descendants(element('devices').children[index]).find(child => child.className?.split(' ').includes(name));
const rowName = index => rowButton(index, 'device-name').textContent;
const grantRow = accountId => element('grants').children.find(row => row.dataset.account === accountId);
const remoteAccess = accountId => grantRow(accountId).querySelector('[name=allow_remote]');
const regionFilter = level => element(`filter-${level}`);
const regionOption = (level, label) => regionFilter(level).children.find(option => option.textContent === label);
const chooseRegion = (level, label) => change(`filter-${level}`, regionOption(level, label).value);
const document = {
  getElementById: id => { assert.ok(elements.has(id), `页面缺少 ${id}`); return element(id); },
  createElement: tag => new Element('', tag),
  createTextNode: text => ({textContent: text}),
  querySelectorAll: selector => [...new Set([...elements.values(), ...[...elements.values()].flatMap(descendants)])].filter(node => selector === 'button' && node.tagName === 'button'),
  body: new Element('body'),
  get activeElement() { return active; },
  execCommand: command => {
    assert.equal(command, 'copy'); fallbackCalls++;
    if (!element('editor').hidden) assert.equal(chosen.parentNode, element('editor'), '兼容复制节点位于已打开的设备详情内');
    if (fallbackWorks) copied.push(chosen.value);
    return fallbackWorks;
  },
};
const navigator = {clipboard: {writeText: async value => {copied.push(value);}}};
let records = [], accountRecords = [], grantRecords = [];
let hasConfigBackup = false;
const created = {device_id: 'device-1234567890abcdef1234567890abcdef', device_sn: '000012345678', display_name: '一号网关<img onerror=alert(1)>', token: 'first-token', enabled: true};
const regionCatalog = {'广东省': {'深圳市': ['南山区', '福田区'], '东莞市': []}, '浙江省': {'杭州市': ['余杭区']}};
const response = (body, status = 200) => ({ok: status < 400, status, json: async () => body});
const fetch = async (url, options) => {
  calls.push({url, options});
  if (url === '/api/v1/auth/me') return response({username: 'admin', role: 'admin'});
  if (url === '/api/v1/auth/session') return response({username: 'worker', role: 'operator', can_create_device: true});
  if (url === '/api/v1/accounts') return response(accountRecords.map(account => ({...account})));
  if (url === '/api/v1/device-regions' && options.method === 'GET') {
    return failRegionCatalog ? response({error: '地区目录加载失败'}, 503) : response(regionCatalog);
  }
  if (url === '/api/v1/device-regions' && options.method === 'PUT') {
    if (failBatch) return response({error: '批量保存失败'}, 503);
    const {device_ids, region} = JSON.parse(options.body);
    records = records.map(record => device_ids.includes(record.device_id) ? {...record, region} : record);
    return response(null, 204);
  }
  if (url === '/api/v1/devices' && options.method === 'POST') {
    if (holdCreate) await new Promise(resolve => {finishCreate = resolve;});
    if (failCreate) return response({error: '设备编号已存在'}, 409);
    const settings = JSON.parse(options.body);
    const device = {...created, ...settings};
    records = [{...device}]; delete records[0].token;
    return response(device, 201);
  }
  if (url === '/api/v1/devices') return failReload ? response({error: '刷新失败'}, 503) : response(records);
  if (url.endsWith('/grants')) {
    if (options.method === 'PUT') { grantRecords = JSON.parse(options.body); return response(null, 204); }
    if (failGrants) return response({error: '读取设备权限失败'}, 503);
    return response(grantRecords);
  }
  if (url.endsWith('/token')) return response({...created, token: 'rotated-token'});
  if (url === `/api/v1/devices/${created.device_id}` && options.method === 'PUT') {
    if (holdDeviceUpdate) await new Promise(resolve => {finishDeviceUpdate = resolve;});
    if (failDeviceUpdate) return response({error: '设备保存失败'}, 503);
    if (duplicateSn) return response({error: '设备编号已存在'}, 409);
    const {grants, ...settings} = JSON.parse(options.body);
    if (grants !== undefined) grantRecords = grants;
    const updated = {...records[0], ...settings};
    records = [updated]; return response(updated);
  }
  if (url === `/api/v1/devices/${created.device_id}` && options.method === 'DELETE') {
    if (hasConfigBackup && !records[0].device_sn)
      return response({error:'该设备已有配置备份，请先补录设备编号并保存，再删除设备'}, 409);
    records = []; return response(null, 204);
  }
  throw Error(`未预期请求 ${url}`);
};
let confirmResult = true;
const confirmations = [];
const context = vm.createContext({document, navigator, fetch, TextEncoder, confirm: text => {confirmations.push(text); return confirmResult;},
  Option: class extends Element {constructor(text,value) {super('', 'option'); this.textContent = text; this.value = value;}},
  location: {assign() {}}, FormData: class {get(key) {return element({display_name:'create-name',device_sn:'create-sn'}[key]).value;}},
  window: {addEventListener: (type, handler) => {windowEvents[type] = handler;}},
});
vm.runInContext(SOURCE, context);
async function settle() {
  for (let i = 0; i < 30; i++) {
    await new Promise(resolve => setImmediate(resolve));
    if (!vm.runInContext('busy', context)) return;
  }
  throw Error('页面操作未结束');
}
async function click(id) {element(id).listeners.click({target: element(id)}); await settle();}
async function clickRow(index, name) {const button = rowButton(index, name); assert.ok(button); button.listeners.click({target: button}); await settle();}
function change(id, value) {const field = element(id); field.value = value; field.listeners.change?.({target: field});}
function checkRow(index) {const field = rowButton(index, 'select-device'); field.checked = true; field.listeners.change({target: field});}
function escapeDialog(id = 'create-dialog') {
  const event = {defaultPrevented: false, preventDefault() {this.defaultPrevented = true;}};
  element(id).listeners.cancel(event);
  if (!event.defaultPrevented) element(id).close();
  return event;
}
function escapeEditor(target = document.activeElement) {
  const event = {key: 'Escape', target, defaultPrevented: false, preventDefault() {this.defaultPrevented = true;}};
  windowEvents.keydown(event);
  return event;
}
async function save() {const form=element('edit-form'); form.listeners.submit({target:form,preventDefault(){}}); await settle();}
async function create(sn = created.device_sn) {
  const form = element('create-form');
  element('create-name').value = created.display_name;
  element('create-sn').value = sn;
  form.listeners.submit({target: form, preventDefault() {}}); await settle();
}
async function assertCleared() {
  assert.equal(element('credential-panel').hidden, true);
  for (const id of ['credential-name', 'credential-id', 'credential']) assert.equal(element(id).value, '');
  assert.equal(element('credential').type, 'password');
}
'''
        source = "const PAGE=" + json.dumps(page) + ";const SOURCE=" + json.dumps(script) + ";\n"
        source += f"const REGION_CATALOG_FAILS={json.dumps(region_catalog_fails)};\n"
        source += harness + "\n(async () => {await settle();\n" + scenario
        source += "\n})().catch(error => {console.error(error); process.exitCode = 1;});"
        result = subprocess.run([node], input=source, capture_output=True, text=True, encoding="utf-8", timeout=15)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # 使用 Node 解析实际页面脚本，拒绝交付语法错误。
    def test_device_page_script_syntax(self):
        page = PAGE.read_text(encoding="utf-8")
        script = re.search(r'<script type="module">([\s\S]*?)</script>', page).group(1)
        node = shutil.which("node")
        self.assertIsNotNone(node)
        result = subprocess.run([node, "--check", "--input-type=module"], input=script,
                                capture_output=True, text=True, encoding="utf-8", timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)

    # 创建时输入中文名称和铭牌编号，读取服务器生成的 ID 与令牌，动态名称不能执行 HTML。
    def test_create_with_name_and_copy_credentials(self):
        page = PAGE.read_text(encoding="utf-8")
        form = re.search(r'<form id="create-form"[\s\S]*?</form>', page).group()
        self.assertNotIn('name="device_id"', form)
        self.assertIn('name="display_name"', form)
        self.run_scenario(r'''
await create();
const request = calls.find(call => call.url === '/api/v1/devices' && call.options.method === 'POST');
assert.deepEqual(JSON.parse(request.options.body), {display_name: created.display_name, device_sn: created.device_sn});
assert.ok(element('selected-sn').textContent.includes(created.device_sn));
assert.equal(element('edit-sn').value, created.device_sn);
assert.equal(element('credential-panel').hidden, false);
assert.equal(element('credential-name').value, created.display_name);
assert.equal(element('credential-id').value, created.device_id);
assert.equal(element('credential').value, created.token);
assert.equal(element('credential').type, 'password');
assert.equal(vm.runInContext('selected.token', context), undefined);
await click('copy-name'); await click('copy-id'); await click('copy-token'); await click('copy-config');
assert.deepEqual(copied.slice(0, 3), [created.display_name, created.device_id, created.token]);
assert.equal(copied[3], `设备名称：${created.display_name}\n设备 ID：${created.device_id}\n设备令牌：${created.token}`);
assert.equal(element('credential').type, 'password');
await click('reveal'); assert.equal(element('credential').type, 'text');
await click('dismiss'); await assertCleared();
''')

    # 两个备案入口按 UTF-8 字节校验，保留编号开头的零并在提交前去除首尾空白。
    def test_device_sn_contract_on_both_create_pages(self):
        for operator in (False, True):
            with self.subTest(operator_page=operator):
                page = PAGE.with_name("device-create.html") if operator else PAGE
                markup = page.read_text(encoding="utf-8")
                self.assertRegex(markup, r'<input id="create-sn"[^>]*name="device_sn"[^>]*required')
                self.run_scenario(r'''
const isOperator = elements.has('device-fields');
if (!isOperator) await click('open-create');
const error = element(isOperator ? 'message' : 'create-error');
const posts = () => calls.filter(call => call.options.method === 'POST');
for (const invalid of ['', '  ', 'A\x01B', 'A\u009fB', '0'.repeat(129), '号'.repeat(43)]) {
  await create(invalid);
  assert.match(error.textContent, /设备编号/);
  assert.equal(posts().length, 0);
}
const sn = '00' + '号'.repeat(42);
await create('  ' + sn + '  ');
assert.equal(posts().length, 1);
assert.deepEqual(JSON.parse(posts()[0].options.body), {display_name:created.display_name,device_sn:sn});
assert.equal(element('credential-id').value, created.device_id);
''', operator_page=operator)

    # 运维人员只能在添加页面提交编号，服务端冲突保留草稿，成功后仍可复制接入凭据。
    def test_operator_create_duplicate_retry_and_reset(self):
        self.run_scenario(r'''
assert.equal(element('device-fields').disabled, false);
change('create-province', '广东省'); change('create-city', '深圳市');
failCreate = true;
await create();
assert.equal(element('message').textContent, '设备编号已存在');
assert.equal(element('create-sn').value, created.device_sn);
assert.equal(element('create-form').hidden, false);
failCreate = false;
await create('0001');
assert.deepEqual(JSON.parse(calls.at(-1).options.body), {
  display_name:created.display_name,device_sn:'0001',region:{province:'广东省',city:'深圳市',district:null},
});
assert.equal(element('credential-panel').hidden, false);
assert.ok(element('created-device').textContent.includes('0001'));
assert.ok(element('created-device').textContent.includes(created.display_name));
await click('copy-id'); await click('copy-token');
assert.deepEqual(copied, [created.device_id,created.token]);
await click('create-another');
for (const id of ['create-name','create-sn','credential-id','credential-token']) assert.equal(element(id).value,'');
assert.equal(element('created-device').textContent, '');
assert.equal(element('create-form').hidden, false);
''', operator_page=True)

    # 存量设备可先改其他信息，补录后禁止清空；纠错确认、发生冲突或撤销时保持原登记与草稿。
    def test_backfill_and_correct_sn_through_unified_save(self):
        self.run_scenario(r'''
records = [{device_id:created.device_id,display_name:'旧设备',device_sn:'',enabled:true}];
await click('refresh'); await clickRow(0, 'manage-device');
const sn = element('edit-sn');
const writes = () => calls.filter(call => call.options.method === 'PUT').map(call => JSON.parse(call.options.body));
assert.match(element('selected-sn').textContent, /待补录/);
element('display-name').value = '已改名';
await save();
assert.equal('device_sn' in writes().at(-1), false);
sn.value = '  009900  ';
confirmResult = false; await click('close-editor');
assert.equal(element('editor').hidden, false);
assert.match(confirmations.at(-1), /未保存/);
confirmResult = true; await save();
assert.equal(writes().at(-1).device_sn, '009900');
assert.equal(sn.value, '009900');
assert.match(rowButton(0, 'device-sn').textContent, /009900/);
assert.match(element('selected-sn').textContent, /009900/);
for (const invalid of ['  ', 'A\x01B', '号'.repeat(43)]) {
  sn.value = invalid; await click('editor-access-tab'); await save();
  assert.equal(element('editor-info').hidden, false);
  assert.match(element('editor-message').textContent, /设备编号/);
  assert.equal(writes().length, 2);
}
sn.value = '009901';
confirmResult = false; await save();
assert.match(confirmations.at(-1), /009900.*009901/);
assert.equal(writes().length, 2);
confirmResult = true; duplicateSn = true; await save();
assert.equal(element('editor-message').textContent, '设备编号已存在');
assert.equal(sn.value, '009901');
assert.match(element('selected-sn').textContent, /009900/);
duplicateSn = false; await save();
assert.equal(writes().at(-1).device_sn, '009901');
assert.equal(records[0].device_id, created.device_id);
assert.match(element('selected-sn').textContent, /009901/);
assert.equal(vm.runInContext('hasDraft()', context), false);
''')

    # HTTP 环境无 Clipboard API 或授权失败时仍可复制；后备失败必须提示且清理临时节点。
    def test_copy_http_fallback_and_error(self):
        self.run_scenario(r'''
await create(); navigator.clipboard = undefined;
await click('copy-id'); assert.equal(copied.at(-1), created.device_id);
navigator.clipboard = {writeText: async () => {throw Error('禁止访问');}};
await click('copy-token'); assert.equal(copied.at(-1), created.token);
assert.equal(fallbackCalls, 2); assert.equal(document.body.children.length, 0);
assert.equal(descendants(element('editor')).filter(child => child.tagName === 'textarea').length, 0);
fallbackWorks = false; await click('copy-token');
assert.match(element('message').textContent, /复制失败/);
assert.equal(document.body.children.length, 0);
assert.equal(element('credential').value, created.token);
assert.equal(element('editor').hidden, false);
assert.match(element('editor-message').textContent, /复制失败/);
assert.equal(descendants(element('editor')).filter(child => child.tagName === 'textarea').length, 0);
''')

    # 轮换显示新凭据，切换设备和离开页面都会清理 ID、名称、令牌及明文状态。
    def test_rotate_and_clear_lifecycle(self):
        self.run_scenario(r'''
await create(); await click('rotate');
assert.equal(element('credential-name').value, created.display_name);
assert.equal(element('credential-id').value, created.device_id);
assert.equal(element('credential').value, 'rotated-token');
await clickRow(0, 'manage-device'); await assertCleared();
await click('rotate'); await click('reveal');
windowEvents.pagehide(); await assertCleared();
''')

    # 设备创建已成功但后续刷新失败时，仍必须保留只返回一次的令牌供配置人员保存。
    def test_created_token_survives_followup_failure(self):
        self.run_scenario(r'''
failReload = true; await create();
assert.match(element('message').textContent, /刷新失败/);
assert.equal(element('credential-panel').hidden, false);
assert.equal(element('credential-id').value, created.device_id);
assert.equal(element('credential').value, created.token);
assert.equal(element('editor').hidden, false);
assert.ok(rowButton(0, 'device-sn').textContent.includes(created.device_sn));
assert.ok(element('selected-sn').textContent.includes(created.device_sn));
assert.equal(element('settings-fields').hidden, true);
assert.match(element('editor-message').textContent, /刷新失败/);
''')

    # 一台设备切换通道时更新来源，仍只计一台，离线或禁用时不得残留上次来源。
    def test_online_device_reports_only_its_current_access_path(self):
        self.run_scenario(r'''
const device = {device_id: 'field', display_name: '现场', device_sn: '001', enabled: true, online: true};
records = [device];
const status = () => rowButton(0, 'device-status').textContent;
await click('refresh');
assert.equal(status(), '在线 · 远程模块');
device.via_relay = true;
await click('refresh');
assert.equal(status(), '在线 · 上位机中继');
assert.equal(element('view-count-online').textContent, '1');
assert.equal(element('devices').children.length, 1);
device.online = false;
await click('refresh');
assert.equal(status(), '离线');
device.enabled = false;
await click('refresh');
assert.equal(status(), '已禁用');
''')

    # 搜索和状态筛选仅处理已有列表，已禁用设备不能误计为在线或离线。
    def test_search_status_filter_and_empty_states(self):
        self.run_scenario(r'''
assert.equal(element('device-empty').hidden, false);
assert.equal(element('empty-title').textContent, '暂无现场设备');
records = [
  {device_id: 'device-alpha', display_name: '研发网关', device_sn: '00004567', enabled: true, online: true},
  {device_id: 'device-beta', display_name: '现场网关', device_sn: '', enabled: true, online: false},
  {device_id: 'device-gamma', display_name: '禁用网关', enabled: false, online: true},
];
await click('refresh'); const requestCount = calls.length;
assert.equal(element('devices').children.length, 3);
assert.match(rowButton(1, 'device-sn').textContent, /待补录/);
assert.deepEqual(['all', 'online', 'offline', 'disabled'].map(state => element(`view-count-${state}`).textContent), ['3', '1', '1', '1']);
element('device-search').value = '研发'; element('device-search').listeners.input();
assert.equal(rowName(0), '研发网关');
assert.equal(element('device-count').textContent, '显示 1 / 3 台设备');
element('device-search').value = ' DEVICE-BETA '; element('device-search').listeners.input();
assert.equal(rowName(0), '现场网关');
element('device-search').value = ' 00004567 '; element('device-search').listeners.input();
assert.equal(element('devices').children.length, 1);
assert.equal(rowName(0), '研发网关');
element('device-search').value = '';
for (const [state, name] of [['online', '研发网关'], ['offline', '现场网关'], ['disabled', '禁用网关']]) {
  await click(`view-${state}`);
  assert.equal(element(`view-${state}`).attributes['aria-pressed'], 'true');
  assert.equal(element('devices').children.length, 1);
  assert.equal(rowName(0), name);
}
element('device-search').value = '没有这个设备'; element('device-search').listeners.input();
assert.equal(element('devices').children.length, 0);
assert.equal(element('device-empty').hidden, false);
assert.equal(element('empty-title').textContent, '没有匹配的设备');
assert.equal(element('device-count').textContent, '显示 0 / 3 台设备');
assert.equal(calls.length, requestCount);
''')

    def test_region_picker_resets_children_and_creates_device_without_district(self):
        self.run_scenario(r'''
await click('open-create');
element('create-name').value = created.display_name;
element('create-sn').value = created.device_sn;
change('create-province', '广东省');
const form = element('create-form');
const submit = () => form.listeners.submit({target: form, preventDefault() {}});
submit(); await settle();
assert.match(element('create-error').textContent, /请选择市级地区/);
assert.equal(calls.filter(call => call.options.method === 'POST').length, 0);
change('create-city', '深圳市');
change('create-district', '南山区');
change('create-province', '浙江省');
assert.equal(element('create-city').value, '');
assert.equal(element('create-district').value, '');
change('create-province', '广东省');
change('create-city', '深圳市');
change('create-district', '福田区');
change('create-city', '东莞市');
assert.equal(element('create-district').value, '');
assert.equal(element('create-district').disabled, true);
change('create-city', '深圳市');
assert.equal(element('create-district').disabled, false);
assert.equal(element('create-district').value, '');
failReload = true; submit(); await settle();
const request = calls.find(call => call.url === '/api/v1/devices' && call.options.method === 'POST');
assert.deepEqual(JSON.parse(request.options.body).region, {province: '广东省', city: '深圳市', district: null});
chooseRegion('province', '广东省');
assert.ok(regionOption('city', '深圳市'));
chooseRegion('city', '深圳市');
assert.equal(regionOption('district', '福田区'), undefined);
assert.equal(regionFilter('district').disabled, true);
assert.equal(element('credential').value, created.token);
assert.equal(element('settings-fields').hidden, true);
assert.match(element('editor-message').textContent, /刷新失败/);
''')

    def test_batch_regions_exclude_hidden_checks_and_remove_empty_branches(self):
        self.run_scenario(r'''
records = [
  {device_id: 'offline', display_name: '南山网关', enabled: true, online: false, region: {province: '广东省', city: '深圳市', district: '南山区'}},
  {device_id: 'online', display_name: '福田网关', enabled: true, online: true, region: {province: '广东省', city: '深圳市', district: '福田区'}},
  {device_id: 'unassigned', display_name: '未归类网关', enabled: true, online: true},
];
await click('refresh');
assert.equal(regionOption('province', '浙江省'), undefined);
assert.equal(regionFilter('city').disabled, true);
assert.equal(regionFilter('district').disabled, true);
chooseRegion('province', '广东省');
assert.equal(regionFilter('city').disabled, false);
assert.equal(regionFilter('district').disabled, true);
assert.equal(element('view-count-all').textContent, '3');
assert.deepEqual([rowName(0), rowName(1)], ['南山网关', '福田网关']);
checkRow(0); checkRow(1);
await click('view-online');
element('device-search').value = '福田'; element('device-search').listeners.input();
assert.equal(element('open-batch').textContent, '批量归类（1）');
chooseRegion('city', '深圳市');
assert.ok(regionOption('district', '南山区'));
chooseRegion('district', '福田区');
chooseRegion('city', '全部城市');
assert.equal(regionFilter('district').value, '');
assert.equal(regionFilter('district').disabled, true);
chooseRegion('city', '深圳市');
chooseRegion('district', '福田区');
chooseRegion('province', '全部省份');
assert.equal(regionFilter('city').value, '');
assert.equal(regionFilter('city').disabled, true);
assert.equal(regionFilter('district').value, '');
assert.equal(regionFilter('district').disabled, true);
chooseRegion('province', '广东省');
chooseRegion('city', '深圳市');
chooseRegion('district', '福田区');
assert.equal(rowName(0), '福田网关');
await click('open-batch');
const unassigned = element('batch-province').children.find(option => option.textContent === '未归类');
change('batch-province', unassigned.value);
const form = element('batch-form');
const submit = () => form.listeners.submit({target: form, preventDefault() {}});
failBatch = true; submit(); await settle();
assert.equal(element('batch-dialog').open, true);
assert.equal(element('batch-error').textContent, '批量保存失败');
assert.equal(element('batch-province').value, unassigned.value);
assert.ok(regionOption('district', '福田区'));
failBatch = false; submit(); await settle();
const request = calls.filter(call => call.url === '/api/v1/device-regions' && call.options.method === 'PUT').at(-1);
assert.deepEqual(JSON.parse(request.options.body), {device_ids: ['online'], region: null});
assert.equal(regionOption('district', '福田区'), undefined);
assert.equal(regionFilter('province').value, '广东省');
assert.equal(regionFilter('city').value, '深圳市');
assert.equal(regionFilter('district').value, '');
assert.equal(element('open-batch').hidden, true);
assert.equal(records[0].region.district, '南山区');
assert.equal(records[1].region, null);
chooseRegion('province', '未归类');
assert.equal(regionFilter('city').disabled, true);
assert.equal(regionFilter('district').disabled, true);
assert.equal(rowName(0), '福田网关');
''')

    def test_edit_keeps_saved_region_when_catalog_is_unavailable_or_missing_path(self):
        self.run_scenario(r'''
const oldRegion = {province: '广东省', city: '深圳市', district: '旧区名'};
records = [{device_id: created.device_id, display_name: created.display_name, enabled: true, region: oldRegion}];
await click('refresh');
chooseRegion('province', '广东省');
chooseRegion('city', '深圳市');
assert.ok(regionOption('district', '旧区名'));
await clickRow(0, 'manage-device');
assert.equal(element('edit-district').value, '旧区名');
assert.equal(element('edit-province').disabled, true);
element('display-name').value = '保存设备名称';
await save();
assert.deepEqual(JSON.parse(calls.filter(call => call.options.method === 'PUT').at(-1).options.body), {display_name: '保存设备名称', enabled: true, grants: []});
assert.deepEqual(records[0].region, oldRegion);
await click('close-editor'); failRegionCatalog = false; await click('refresh');
chooseRegion('district', '旧区名');
await clickRow(0, 'manage-device');
assert.equal(element('edit-province').disabled, false);
assert.equal(element('edit-district').value, '旧区名');
await save();
assert.equal('region' in JSON.parse(calls.filter(call => call.options.method === 'PUT').at(-1).options.body), false);
change('edit-district', ''); await save();
assert.deepEqual(JSON.parse(calls.filter(call => call.options.method === 'PUT').at(-1).options.body).region, {province: '广东省', city: '深圳市', district: null});
assert.equal(regionFilter('province').value, '广东省');
assert.equal(regionFilter('city').value, '深圳市');
assert.equal(regionFilter('district').value, '');
const unassigned = element('edit-province').children.find(option => option.textContent === '未归类');
change('edit-province', unassigned.value); await save();
assert.equal(JSON.parse(calls.filter(call => call.options.method === 'PUT').at(-1).options.body).region, null);
assert.equal(regionFilter('province').value, '');
assert.equal(regionFilter('city').value, '');
assert.equal(rowButton(0, 'device-region').textContent, '未归类');
''', region_catalog_fails=True)

    # 表格 ID 可缩略，但复制必须使用完整值且保留当前一次性凭据。
    def test_table_id_copy_does_not_select_or_clear_token(self):
        self.run_scenario(r'''
await create();
const row = element('devices').children[0];
assert.equal(rowName(0), created.display_name, '表格设备名称');
const code = descendants(row).find(child => child.tagName === 'code');
assert.notEqual(code.textContent, created.device_id);
assert.equal(code.title, created.device_id);
const requestCount = calls.length, selectedBefore = vm.runInContext('selected', context);
element('device-search').value = created.device_id; element('device-search').listeners.input();
assert.equal(element('devices').children.length, 1);
assert.ok(rowButton(0, 'manage-device').attributes['aria-label'].includes(created.device_sn));
await clickRow(0, 'copy-device-id');
assert.equal(copied.at(-1), created.device_id);
assert.equal(calls.length, requestCount);
assert.equal(vm.runInContext('selected', context), selectedBefore);
assert.equal(element('credential').value, created.token);
assert.equal(element('credential-panel').hidden, false);
await clickRow(0, 'manage-device');
assert.equal(calls.at(-1).url, `/api/v1/devices/${created.device_id}/grants`);
assert.equal(element('selected-title').textContent, created.display_name, '管理中的设备名称');
assert.equal(element('selected-id').textContent, created.device_id);
assert.equal(element('editor').hidden, false);
await assertCleared();
''')

    # 取消不创建，服务端失败保留弹窗草稿；成功后关闭弹窗并显示凭据。
    def test_create_dialog_cancel_error_and_retry(self):
        self.run_scenario(r'''
const initialCalls = calls.length;
await click('open-create'); assert.equal(element('create-dialog').open, true);
element('create-name').value = '未提交草稿';
element('create-sn').value = '0009';
await click('cancel-create'); assert.equal(element('create-dialog').open, false);
assert.equal(calls.length, initialCalls);
await click('open-create'); assert.equal(element('create-name').value, '');
assert.equal(element('create-sn').value, '');
element('create-name').value = '  一号网关  '; failCreate = true;
element('create-sn').value = '  0009  ';
const form = element('create-form');
form.listeners.submit({target: form, preventDefault() {}}); await settle();
assert.equal(element('create-dialog').open, true);
assert.equal(element('create-name').value, '  一号网关  ');
assert.equal(element('create-sn').value, '  0009  ');
assert.equal(element('create-error').textContent, '设备编号已存在');
assert.equal(element('message').className, 'status-banner error');
assert.deepEqual(JSON.parse(calls.at(-1).options.body), {display_name: '一号网关', device_sn: '0009'});
assert.equal(calls.at(-1).options.headers['X-MskDSP-Action'], 'device');
assert.equal(calls.at(-1).options.credentials, 'same-origin');
assert.equal(calls.at(-1).options.cache, 'no-store');
failCreate = false;
form.listeners.submit({target: form, preventDefault() {}}); await settle();
assert.equal(element('create-dialog').open, false);
assert.equal(element('create-name').value, '');
assert.equal(element('create-sn').value, '');
assert.equal(element('create-error').textContent, '');
assert.equal(element('credential').value, created.token);
await click('open-create'); await click('close-create');
assert.equal(element('create-dialog').open, false);
await click('open-create');
assert.equal(escapeDialog().defaultPrevented, false);
assert.equal(element('create-dialog').open, false);
''')

    # 等待创建时禁止重复请求与关闭弹窗，避免误以为取消了已经发出的操作。
    def test_create_busy_blocks_duplicates_and_escape(self):
        self.run_scenario(r'''
await click('open-create'); holdCreate = true;
const form = element('create-form'); element('create-name').value = created.display_name;
element('create-sn').value = created.device_sn;
form.listeners.submit({target: form, preventDefault() {}});
assert.equal(vm.runInContext('busy', context), true);
assert.equal(element('cancel-create').disabled, true);
form.listeners.submit({target: form, preventDefault() {}});
element('cancel-create').listeners.click(); element('close-create').listeners.click();
assert.equal(escapeDialog().defaultPrevented, true);
assert.equal(element('create-dialog').open, true);
assert.equal(calls.filter(call => call.options.method === 'POST').length, 1);
finishCreate(); await settle();
assert.equal(element('create-dialog').open, false);
assert.equal(vm.runInContext('busy', context), false);
assert.equal(element('cancel-create').disabled, false);
for (const button of document.querySelectorAll('button')) assert.equal(button.disabled, false);
assert.equal(element('credential').value, created.token);
''')

    # 详情与列表并排使用，关闭和 Escape 清除选择、权限以及一次性凭据。
    def test_manage_pane_open_close_escape_and_focus(self):
        self.run_scenario(r'''
assert.equal(element('editor').tagName, 'aside');
assert.equal(element('editor').hidden, true);
await create();
element('grants').append(new Element('', 'div'));
assert.equal(element('editor').hidden, false);
assert.equal(document.activeElement, element('selected-title'));
assert.equal(element('settings-fields').hidden, false);
assert.equal(element('grants').children.length, 1);
assert.equal(vm.runInContext('selected.device_id', context), created.device_id);
await click('reveal');
await click('close-editor');
assert.equal(element('editor').hidden, true);
assert.equal(document.activeElement, element('open-create'));
assert.equal(vm.runInContext('selected', context), null);
assert.equal(element('grants').children.length, 0);
assert.equal(element('settings-fields').hidden, true);
await assertCleared();
assert.equal(element('devices').children[0].className, '');
await clickRow(0, 'device-name');
assert.equal(element('editor').hidden, false);
assert.equal(document.activeElement, element('selected-title'));
assert.equal(element('selected-title').textContent, created.display_name);
await click('rotate'); await click('reveal');
assert.equal(escapeEditor().defaultPrevented, true);
assert.equal(element('editor').hidden, true);
assert.equal(document.activeElement, rowButton(0, 'device-name'));
assert.equal(vm.runInContext('selected', context), null);
await assertCleared();
''')

    def test_manage_pane_keeps_both_drafts_while_using_list_and_guards_discard(self):
        self.run_scenario(r'''
const first = {device_id: 'first', display_name: '研发网关', enabled: true, online: true};
const second = {device_id: 'second', display_name: '现场网关', enabled: true, online: false};
records = [first, second];
accountRecords = [{id: 'operator', username: 'worker', display_name: '人员', role: 'operator', enabled: true}];
await click('refresh'); await clickRow(0, 'manage-device');
element('display-name').value = '新名称';
await click('editor-access-tab');
assert.equal(element('editor-info').hidden, true);
assert.equal(element('editor-access').hidden, false);
assert.equal(element('editor-access-tab').attributes['aria-pressed'], 'true');
remoteAccess('operator').click();
const sameDeviceRequestCount = calls.length;
await clickRow(0, 'device-name');
assert.equal(calls.length, sameDeviceRequestCount);
assert.equal(confirmations.length, 0);
assert.equal(remoteAccess('operator').checked, true);
await click('view-offline');
assert.equal(rowName(0), second.display_name);
assert.equal(element('selected-title').textContent, first.display_name);
const requestCount = calls.length;
confirmResult = false;
await clickRow(0, 'device-name'); await click('close-editor'); await click('refresh');
assert.equal(escapeEditor(element('selected-title')).defaultPrevented, true);
assert.equal(calls.length, requestCount);
assert.equal(confirmations.filter(text => text.includes('未保存')).length, 4);
assert.equal(element('editor').hidden, false);
await click('editor-info-tab');
assert.equal(element('display-name').value, '新名称');
assert.equal(remoteAccess('operator').checked, true);
const leave = {prevented: false, preventDefault() {this.prevented = true;}};
windowEvents.beforeunload(leave); assert.equal(leave.prevented, true);
confirmResult = true; failGrants = true;
await clickRow(0, 'device-name');
assert.equal(element('selected-title').textContent, first.display_name);
assert.equal(element('display-name').value, '新名称');
assert.equal(remoteAccess('operator').checked, true);
failGrants = false;
await clickRow(0, 'device-name');
assert.equal(element('selected-title').textContent, second.display_name);
assert.equal(element('editor-info').hidden, false);
assert.equal(element('display-name').value, second.display_name);
assert.equal(remoteAccess('operator').checked, false);
leave.prevented = false; windowEvents.beforeunload(leave); assert.equal(leave.prevented, false);
''')

    def test_invalid_name_moves_from_permissions_to_basic_info(self):
        self.run_scenario(r'''
await create(); await click('editor-access-tab');
element('display-name').value = '';
element('display-name').validity.valid = false;
await save();
assert.equal(element('editor-info').hidden, false);
assert.equal(document.activeElement, element('display-name'));
assert.equal(calls.filter(call => call.options.method === 'PUT').length, 0);
''')

    # 已有备份的旧设备须先登记编号，管理员补录并保存后可继续删除。
    def test_legacy_device_with_backup_must_register_before_deletion(self):
        self.run_scenario(r'''
records = [{device_id:created.device_id,display_name:'旧设备',device_sn:'',enabled:true}];
hasConfigBackup = true;
await click('refresh'); await clickRow(0, 'manage-device');
element('edit-sn').value = '0012';
await click('editor-access-tab'); await click('delete');
assert.equal(element('editor').hidden, false);
assert.equal(element('editor-info').hidden, false);
assert.equal(document.activeElement, element('edit-sn'));
assert.match(element('editor-message').textContent, /已有配置备份.*先补录设备编号/);
assert.equal(element('edit-sn').value, '0012');
assert.equal(records[0].device_sn, '');
await save(); await click('delete');
assert.equal(records.length, 0);
assert.equal(element('editor').hidden, true);
''')

    # 保存失败在详情中反馈并保留草稿，保存成功后继续管理当前设备。
    def test_manage_save_errors_and_success_keep_pane_open(self):
        self.run_scenario(r'''
await create(); failDeviceUpdate = true;
element('display-name').value = '修改后的名称';
const form = element('edit-form');
form.listeners.submit({target: form, preventDefault() {}}); await settle();
assert.equal(element('editor').hidden, false);
assert.equal(element('display-name').value, '修改后的名称');
assert.equal(element('editor-message').textContent, '设备保存失败');
assert.equal(element('editor-message').className, 'status-banner error');
assert.equal(element('credential').value, created.token);
failDeviceUpdate = false;
form.listeners.submit({target: form, preventDefault() {}}); await settle();
assert.equal(element('editor').hidden, false);
assert.equal(element('selected-title').textContent, '修改后的名称');
assert.match(element('editor-message').textContent, /设备设置和权限已保存/);
await click('delete');
assert.match(confirmations.at(-1), /编号.*不可复用/);
assert.equal(element('editor').hidden, true);
assert.equal(element('devices').children.length, 0);
assert.equal(vm.runInContext('selected', context), null);
await assertCleared();
''')

    # 保存请求尚未完成时阻止关闭和 Escape，结束后恢复关闭并清理凭据。
    def test_manage_busy_blocks_close_and_escape(self):
        self.run_scenario(r'''
await create(); holdDeviceUpdate = true;
const form = element('edit-form');
form.listeners.submit({target: form, preventDefault() {}});
assert.equal(vm.runInContext('busy', context), true);
assert.equal(element('close-editor').disabled, true);
element('close-editor').listeners.click();
assert.equal(escapeEditor().defaultPrevented, true);
assert.equal(element('editor').hidden, false);
assert.equal(vm.runInContext('selected.device_id', context), created.device_id);
while (!finishDeviceUpdate) await new Promise(resolve => setImmediate(resolve));
finishDeviceUpdate(); await settle();
assert.equal(element('editor').hidden, false);
assert.equal(element('close-editor').disabled, false);
await click('close-editor');
assert.equal(element('editor').hidden, true);
await assertCleared();
''')


    def test_unified_save_submits_settings_and_grants_once_and_preserves_failed_draft(self):
        page = PAGE.read_text(encoding="utf-8")
        self.assertNotIn('id="save-grants"', page)
        self.assertIn('id="save-device"', page)
        self.run_scenario(r'''
accountRecords = [{id: 'operator', username: 'worker', display_name: '人员', role: 'operator', enabled: true}];
await create();
element('display-name').value = '统一修改';
element('enabled').checked = false;
remoteAccess('operator').click();
confirmResult = false; await save();
assert.equal(calls.filter(call => call.options.method === 'PUT').length, 0);
confirmResult = true; failDeviceUpdate = true; await save();
assert.equal(records[0].display_name, created.display_name);
assert.equal(element('display-name').value, '统一修改');
assert.equal(element('enabled').checked, false);
assert.equal(remoteAccess('operator').checked, true);
assert.equal(element('editor').hidden, false);
failDeviceUpdate = false; holdDeviceUpdate = true;
const form = element('edit-form');
form.listeners.submit({target: form, preventDefault(){}});
form.listeners.submit({target: form, preventDefault(){}});
element('close-editor').listeners.click();
assert.equal(escapeEditor().defaultPrevented, true);
while (!finishDeviceUpdate) await new Promise(resolve => setImmediate(resolve));
assert.equal(calls.filter(call => call.options.method === 'PUT').length, 2);
finishDeviceUpdate(); await settle();
const writes=calls.filter(call => call.options.method === 'PUT');
assert.equal(writes.at(-1).url, `/api/v1/devices/${created.device_id}`);
assert.deepEqual(JSON.parse(writes.at(-1).options.body), {display_name:'统一修改',enabled:false,grants:[{account_id:'operator',allow_grpc:true,allow_ssh:true}]});
assert.equal(records[0].display_name,'统一修改');
assert.equal(records[0].enabled,false);
assert.deepEqual(grantRecords,[{account_id:'operator',allow_grpc:true,allow_ssh:true}]);
assert.equal(remoteAccess('operator').checked, true);
''')

    def test_save_locks_editor_inputs_and_restores_previous_state_on_success_or_failure(self):
        self.run_scenario(r'''
accountRecords = [
  {id:'worker',username:'worker',display_name:'人员',role:'operator',enabled:true},
  {id:'other',username:'other',display_name:'另一人员',role:'operator',enabled:true},
];
await create();
assert.equal(remoteAccess('worker').disabled, false, '创建中的动态授权输入结束后恢复');
for (const failure of [true, false]) {
  const worker = remoteAccess('worker');
  const other = remoteAccess('other');
  other.disabled = true;
  holdDeviceUpdate = true; failDeviceUpdate = failure; finishDeviceUpdate = null;
  const form = element('edit-form');
  form.listeners.submit({target:form,preventDefault(){}});
  for (const control of [element('display-name'),element('edit-sn'),element('enabled'),worker,other]) assert.equal(control.disabled,true,'保存期间锁定设备输入');
  assert.equal(element('create-name').disabled,false,'设备编辑锁不影响创建表单');
  while (!finishDeviceUpdate) await new Promise(resolve => setImmediate(resolve));
  finishDeviceUpdate(); await settle();
  assert.equal(element('display-name').disabled,false);
  assert.equal(element('edit-sn').disabled,false);
  assert.equal(element('enabled').disabled,false);
  assert.equal(remoteAccess('worker').disabled,false);
  assert.equal(remoteAccess('other').disabled,failure,'失败保留草稿控件原有禁用状态，成功使用重新渲染的状态');
}
// 操作过程中 select 新建的授权控件同样要锁定，结束后解除。
await vm.runInContext(`operation(async()=>{await select(selected,true); if(!$('grants').querySelectorAll('input').every(input=>input.disabled)) throw Error('动态授权未锁定');})`,context);
await settle();
assert.ok(!element('editor-message').textContent.includes('动态授权未锁定'));
for (const control of element('grants').querySelectorAll('input')) assert.equal(control.disabled,false);
''')

    # 首次读取权限失败时保留设备列表，避免提交其他设备的权限。
    def test_manage_load_failure_does_not_open_pane(self):
        self.run_scenario(r'''
await create(); await click('close-editor'); failGrants = true;
await clickRow(0, 'manage-device');
assert.equal(element('editor').hidden, true);
assert.equal(vm.runInContext('selected', context), null);
assert.equal(element('message').textContent, '读取设备权限失败');
assert.equal(element('grants').children.length, 0);
await assertCleared();
''')
