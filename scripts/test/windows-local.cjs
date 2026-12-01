const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const { Machine } = require('smolmachines');

async function main() {
  const availability = Machine.localAvailability();
  if (!availability.available) {
    if (process.argv.includes('--allow-no-whp') &&
        availability.code === 'HYPERVISOR_UNAVAILABLE' &&
        availability.reason.includes('Windows Hypervisor Platform')) {
      console.log(availability.reason);
      return;
    }
    throw Error(JSON.stringify(availability));
  }

  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'smol sdk '));
  try {
    await fs.writeFile(path.join(dir, 'input'), 'from host');
    const vm = await Machine.create({ mounts: [{ source: dir, target: '/project' }] }, { target: 'local' });
    try {
      const result = await vm.exec(['sh', '-c', 'cat /project/input && printf guest > /project/output']);
      assert.equal(result.exitCode, 0, result.stderr);
      assert.equal(result.stdout, 'from host');
      assert.equal(await fs.readFile(path.join(dir, 'output'), 'utf8'), 'guest');
    } finally {
      await vm.delete();
    }
  } finally {
    await fs.rm(dir, { recursive: true, force: true });
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
