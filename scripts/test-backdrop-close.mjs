import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

async function loadUseBackdropClose() {
  const refs = [];
  let cursor = 0;
  const context = vm.createContext({});
  const source = fs.readFileSync(new URL('../renderer/src/hooks/useBackdropClose.js', import.meta.url), 'utf8');
  const module = new vm.SourceTextModule(source, { context });

  await module.link(async (specifier) => {
    if (specifier !== 'react') {
      throw new Error(`Unexpected dependency: ${specifier}`);
    }
    return new vm.SyntheticModule(['useRef'], function () {
      this.setExport('useRef', (initialValue) => {
        const index = cursor++;
        if (!(index in refs)) {
          refs[index] = { current: initialValue };
        }
        return refs[index];
      });
    }, { context });
  });
  await module.evaluate();

  return (onClose) => {
    cursor = 0;
    return module.namespace.useBackdropClose(onClose);
  };
}

test('点击遮罩层空白处时触发关闭', async () => {
  const render = await loadUseBackdropClose();
  const overlay = { id: 'overlay' };
  let closeCount = 0;
  const handlers = render(() => {
    closeCount += 1;
  });

  handlers.onPointerDown({ button: 0, target: overlay, currentTarget: overlay });
  handlers.onPointerUp({ target: overlay, currentTarget: overlay });
  handlers.onClick({ target: overlay, currentTarget: overlay });

  assert.equal(closeCount, 1);
});

test('弹窗内按下拖出到遮罩层松开时不触发关闭', async () => {
  const render = await loadUseBackdropClose();
  const overlay = { id: 'overlay' };
  const input = { id: 'input' };
  let closeCount = 0;
  const handlers = render(() => {
    closeCount += 1;
  });

  handlers.onPointerDown({ button: 0, target: input, currentTarget: overlay });
  handlers.onPointerUp({ target: overlay, currentTarget: overlay });
  handlers.onClick({ target: overlay, currentTarget: overlay });

  assert.equal(closeCount, 0);
});

test('遮罩层按下拖入弹窗内松开时不触发关闭', async () => {
  const render = await loadUseBackdropClose();
  const overlay = { id: 'overlay' };
  const dialog = { id: 'dialog' };
  let closeCount = 0;
  const handlers = render(() => {
    closeCount += 1;
  });

  handlers.onPointerDown({ button: 0, target: overlay, currentTarget: overlay });
  handlers.onPointerUp({ target: dialog, currentTarget: overlay });
  handlers.onClick({ target: overlay, currentTarget: overlay });

  assert.equal(closeCount, 0);
});

test('非主按键按下或指针取消后不触发关闭', async () => {
  const render = await loadUseBackdropClose();
  const overlay = { id: 'overlay' };
  let closeCount = 0;
  const handlers = render(() => {
    closeCount += 1;
  });

  handlers.onPointerDown({ button: 2, target: overlay, currentTarget: overlay });
  handlers.onPointerUp({ target: overlay, currentTarget: overlay });
  handlers.onClick({ target: overlay, currentTarget: overlay });
  assert.equal(closeCount, 0);

  handlers.onPointerDown({ button: 0, target: overlay, currentTarget: overlay });
  handlers.onPointerCancel();
  handlers.onClick({ target: overlay, currentTarget: overlay });
  assert.equal(closeCount, 0);
});

test('四个遮罩层组件均已接入 useBackdropClose 且不再直接用 onClick 关闭', () => {
  const files = [
    '../renderer/src/components/Modal.jsx',
    '../renderer/src/components/settings/AboutSettingsTab.jsx',
    '../renderer/src/components/UsageStatsDetailDrawer.jsx',
    '../renderer/src/components/bills/BillDetailDrawer.jsx'
  ];

  for (const relativePath of files) {
    const source = fs.readFileSync(new URL(relativePath, import.meta.url), 'utf8');
    assert.match(source, /useBackdropClose/);
    assert.doesNotMatch(source, /onClick=\{[^}]*currentTarget[^}]*onClose\(\)/);
  }
});
