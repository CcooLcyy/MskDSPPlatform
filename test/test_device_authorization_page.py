"""按账号显式授权的页面实际 JavaScript 行为测试。"""
from pathlib import Path
import unittest

import test_devices_page


class DeviceAuthorizationPageTests(unittest.TestCase):
    run_scenario = test_devices_page.DevicePageTests.run_scenario

    def test_explicit_authorization_hints(self):
        root = Path(__file__).resolve().parents[1]
        devices = (root / "web/devices.html").read_text(encoding="utf-8")
        accounts = (root / "web/accounts.html").read_text(encoding="utf-8")
        self.assertNotIn("为现有账号默认开启", devices)
        self.assertIn("运维人员默认不可见", devices)
        self.assertIn("上位机管理员自动拥有全部已启用设备的远程访问权限", devices)
        self.assertIn("已生效的原单项授权继续有效", devices)
        self.assertIn("管理员自动拥有全部设备", accounts)
        self.assertIn("运维人员仅可访问明确授权的设备", accounts)
        self.assertNotIn("具体功能权限后续配置", accounts)

    def test_admin_has_text_permissions_and_save_only_includes_operators(self):
        self.run_scenario(r'''
accountRecords = [
  {id: 'administrator', username: 'alice', display_name: '管理员', role: 'admin', enabled: true},
  {id: 'operator', username: 'admin', display_name: '运维人员', role: 'operator', enabled: true},
  {id: 'full', username: 'bob', display_name: '已授权人员', role: 'operator', enabled: true},
];
grantRecords = [
  {account_id: 'administrator', allow_grpc: false, allow_ssh: false},
  {account_id: 'full', allow_grpc: true, allow_ssh: true},
];
await create();
const [adminRow, operatorRow] = element('grants').children;
assert.match(descendants(adminRow).map(node => node.textContent).join(''), /管理员.*全部权限/);
assert.equal(adminRow.querySelectorAll('input').length, 0);
assert.deepEqual(operatorRow.querySelectorAll('input').map(input => [input.name, input.type]), [['allow_remote', 'checkbox']]);
assert.equal(remoteAccess('operator').checked, false);
assert.equal(remoteAccess('full').checked, true);
remoteAccess('operator').click();
remoteAccess('full').click();
await save();
const saved = calls.findLast(call => call.options.method === 'PUT');
assert.deepEqual(JSON.parse(saved.options.body).grants, [{account_id: 'operator', allow_grpc: true, allow_ssh: true}]);
assert.equal(grantRow('administrator').querySelectorAll('input').length, 0);
assert.equal(remoteAccess('operator').checked, true);
assert.equal(remoteAccess('full').checked, false);
remoteAccess('operator').click();
await save();
assert.deepEqual(JSON.parse(calls.findLast(call => call.options.method === 'PUT').options.body).grants, []);
''')

    def test_legacy_partial_grants_are_preserved_until_explicitly_changed(self):
        self.run_scenario(r'''
accountRecords = [
  {id: 'module', username: 'module', display_name: '模块人员', role: 'operator', enabled: true},
  {id: 'ssh', username: 'ssh', display_name: '维护人员', role: 'operator', enabled: true},
];
const originalGrants = [
  {account_id: 'module', allow_grpc: true, allow_ssh: false},
  {account_id: 'ssh', allow_grpc: false, allow_ssh: true},
];
grantRecords = originalGrants.map(grant => ({...grant}));
await create();
const visibleText = ({textContent, children = [], hidden}) => hidden ? '' : textContent + children.map(visibleText).join('');
const rowText = accountId => visibleText(grantRow(accountId));
const revoke = (accountId, caption) => {
  const button = grantRow(accountId).querySelectorAll('button').find(node => node.textContent === caption);
  assert.ok(button, caption);
  return button;
};
const savedGrants = () => JSON.parse(calls.findLast(call => call.options.method === 'PUT').options.body).grants;
for (const [id, hint] of [['module', /仅模块访问/], ['ssh', /仅 SSH \/ 纵密维护/]]) {
  assert.equal(remoteAccess(id).checked, false);
  assert.match(rowText(id), hint);
}
remoteAccess('module').click();
remoteAccess('module').click();
assert.match(rowText('module'), /仅模块访问/);
element('display-name').value = '仅修改设备名称';
await save();
assert.deepEqual(savedGrants(), originalGrants);

remoteAccess('module').click();
assert.doesNotMatch(rowText('module'), /仅模块访问/);
revoke('ssh', '撤销原授权').click();
assert.match(rowText('ssh'), /保存后将撤销原授权/);
revoke('ssh', '保留原授权').click();
assert.match(rowText('ssh'), /仅 SSH \/ 纵密维护/);
revoke('ssh', '撤销原授权').click();
assert.deepEqual(grantRecords, originalGrants);
failDeviceUpdate = true;
await save();
assert.deepEqual(savedGrants(), [{account_id: 'module', allow_grpc: true, allow_ssh: true}]);
assert.deepEqual(grantRecords, originalGrants);
assert.equal(remoteAccess('module').checked, true);
assert.equal(revoke('ssh', '保留原授权').disabled, false);
failDeviceUpdate = false;
failReload = true;
await save();
assert.match(element('message').textContent, /刷新失败/);
assert.deepEqual(grantRecords, [{account_id: 'module', allow_grpc: true, allow_ssh: true}]);
assert.equal(remoteAccess('module').checked, true);
assert.equal(remoteAccess('ssh').checked, false);
assert.doesNotMatch(rowText('module'), /仅模块访问/);
assert.doesNotMatch(rowText('ssh'), /仅 SSH \/ 纵密维护/);

failReload = false;
remoteAccess('module').click();
await save();
assert.deepEqual(savedGrants(), []);
assert.deepEqual(grantRecords, []);
''')

    def test_refresh_reloads_current_roles_for_selected_device(self):
        self.run_scenario(r'''
accountRecords = [{id: 'account', username: 'worker', display_name: '人员', role: 'operator', enabled: true}];
await create();
assert.ok(remoteAccess('account'));
accountRecords[0].role = 'admin';
await click('refresh');
assert.equal(remoteAccess('account'), null);
assert.match(descendants(element('grants').children[0]).map(node => node.textContent).join(''), /全部权限/);
accountRecords[0].role = 'operator';
await click('refresh');
assert.equal(remoteAccess('account').checked, false);
assert.equal(element('credential').value, created.token, '刷新权限不清除尚未保存的一次性令牌');
''')

    def test_changed_role_before_save_refreshes_without_writing_stale_grants(self):
        self.run_scenario(r'''
accountRecords = [{id: 'account', username: 'worker', display_name: '人员', role: 'operator', enabled: true}];
await create();
remoteAccess('account').click();
element('display-name').value = '待保存设备名';
element('edit-sn').value = '000099';
element('enabled').checked = false;
accountRecords[0].role = 'admin';
await save();
assert.equal(calls.filter(call => call.options.method === 'PUT').length, 0);
assert.match(element('message').textContent, /账号角色已变化/);
assert.equal(element('display-name').value, '待保存设备名');
assert.equal(element('edit-sn').value, '000099');
assert.equal(element('enabled').checked, false);
assert.equal(remoteAccess('account'), null);
await save();
assert.deepEqual(JSON.parse(calls.findLast(call => call.options.method === 'PUT').options.body).grants, []);
assert.equal(JSON.parse(calls.findLast(call => call.options.method === 'PUT').options.body).device_sn, '000099');
accountRecords[0].role = 'operator';
await save();
assert.equal(calls.filter(call => call.options.method === 'PUT').length, 1);
assert.equal(remoteAccess('account').checked, false);
''')


if __name__ == "__main__":
    unittest.main()
