'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { Worker, parseArgs, identifier, validateAction, locator, bounded } = require('../worker.cjs');
const session = 'bs_12345678-1234-1234-1234-123456789abc';
test('worker accepts only private normalized roots and known session presets', () => {
  assert.equal(parseArgs(['--root', '/tmp/capture', '--session', session, '--preset', 'phone']).preset, 'phone');
  for (const root of ['relative', '/', '/tmp/../tmp/capture', '/tmp/' + 'a'.repeat(110)]) assert.throws(() => parseArgs(['--root', root, '--session', session, '--preset', 'phone']));
  assert.throws(() => parseArgs(['--root', '/tmp/capture', '--session', session, '--preset', 'unknown']));
  for (const id of ['../escape', 'ev_bad', 'ev_12345678-1234-1234-1234-123456789abc/../../']) assert.throws(() => identifier(id, 'ev'));
});
test('actions reject script execution, non-HTTP navigation, credentials and misplaced stdin', () => {
  for (const request of [{args:['eval','process.exit()']},{args:['goto','file:///etc/passwd']},{args:['goto','javascript:alert(1)']},{args:['goto','https://user:pass@example.com']},{args:['click','#ok'],stdin:'secret'},{args:['fill','#name']}]) assert.throws(() => validateAction(request));
  assert.deepEqual(validateAction({args:['fill','label=Password'],stdin:'secret'}), {command:'fill',args:['label=Password']});
});
test('semantic locators use public Playwright APIs without executing caller code', () => {
  const calls = [];
  const page = new Proxy({}, { get: (_, key) => (...args) => calls.push([key,...args]) });
  locator(page, 'role=button[name="Save"]'); locator(page, 'label=Email'); locator(page, 'text=Continue'); locator(page, '#submit');
  assert.deepEqual(calls, [['getByRole','button',{name:'Save',exact:true}],['getByLabel','Email',{exact:true}],['getByText','Continue',{exact:true}],['locator','#submit']]);
  locator(page, 'role=button[name=Save]'); assert.deepEqual(calls.at(-1), ['getByRole','button',{name:'Save',exact:true}]);
  assert.throws(() => locator(page, 'role=button[name=Save'));
});
test('text output is bounded and typed values stay redacted across later observations', () => {
  const worker = new Worker({preset:'phone'}); worker.typedValues.add('private-value');
  assert.equal(worker.outputText('Contains private-value').text, 'Contains [redacted]');
  assert.equal(bounded('x'.repeat(24001)).text.length, 24000);
  assert.equal(bounded('x'.repeat(24001)).truncated, true);
});
test('closing an active recording fails instead of stranding evidence', async () => {
  const worker = new Worker({preset:'phone'}); worker.active = {manifest:{id:'active'}};
  await assert.rejects(worker.handle({method:'close'}), error => error.code === 'already_recording');
});

test('status exposes a consistent active run for recording preflight', async () => {
  const worker = new Worker({preset:'phone',session}); worker.page = {evaluate: async () => ({inner_width:390,inner_height:844,device_scale_factor:3})};
  const idle = await worker.handle({method:'status'}); assert.equal(idle.recording,false); assert.equal(idle.active_run_id,null);
  worker.active = {manifest:{id:'ev_12345678-1234-1234-1234-123456789abc'}};
  const active = await worker.handle({method:'status'}); assert.equal(active.recording,true); assert.equal(active.active_run_id,worker.active.manifest.id);
});

test('64KiB stdin byte budget fits escaped wire data and rejects larger unicode values', () => {
  const {MAX_REQUEST} = require('../worker.cjs');
  const text='\u0001'.repeat(65536);
  assert.doesNotThrow(() => validateAction({args:['fill','label=Password'],stdin:text}));
  assert.ok(Buffer.byteLength(JSON.stringify({request_id:'request',method:'action',args:['fill','label=Password'],stdin:text})+'\n') < MAX_REQUEST);
  assert.doesNotThrow(() => validateAction({args:['type','label=Password'],stdin:'é'.repeat(32768)}));
  assert.throws(() => validateAction({args:['type','label=Password'],stdin:'é'.repeat(32769)}));
  assert.throws(() => validateAction({args:['fill','#field','a'.repeat(65536)]}));
});
test('contract supports dblclick, signed scroll and maximum annotation duration/UTF8 byte count', async () => {
  const worker=new Worker({preset:'phone'}); const calls=[];
  worker.page={locator:()=>({dblclick:async()=>calls.push('dblclick'),hover:async()=>calls.push('hover')}), mouse:{wheel:async(x,y)=>calls.push([x,y]),move:async()=>{}},evaluate:async(_fn,values)=>calls.push(values)};
  await worker.action({args:['dblclick','#save']});await worker.action({args:['scroll','-30','500','#panel']});
  assert.deepEqual(calls.slice(0,3),['dblclick','hover',[-30,500]]);
  await assert.rejects(worker.action({args:['scroll','down','500']}));
  const run='ev_12345678-1234-1234-1234-123456789abc';worker.active={manifest:{id:run}};
  assert.equal((await worker.annotate({run_id:run,text:'é'.repeat(250),duration_ms:30000})).duration_ms,30000);
  await assert.rejects(worker.annotate({run_id:run,text:'é'.repeat(251),duration_ms:30000}));
  await assert.rejects(worker.annotate({run_id:run,text:'text',duration_ms:30001}));
});
test('duration rejects only values outside public 1..600 second range', async () => {
  for(const max_seconds of [0,601,1.5]) await assert.rejects(new Worker({preset:'phone'}).startRecord({run_id:'ev_12345678-1234-1234-1234-123456789abc',max_seconds}),error=>error.code==='invalid_request');
});

test('required recording blocks absent, wrong, stopping and expired runs before any click', async () => {
  const worker=new Worker({preset:'phone'});let clicks=0;worker.page={locator:()=>({click:async()=>clicks++})};
  const run='ev_12345678-1234-1234-1234-123456789abc';
  const request={args:['click','#save'],recording_run_id:run};
  const active=()=>({manifest:{id:run,status:'recording'},child:{exitCode:null,signalCode:null}});
  for(const state of [null,{...active(),manifest:{id:'ev_12345678-1234-1234-1234-123456789abd',status:'recording'}},{...active(),stopping:true},{...active(),stopReason:'max_duration'},{...active(),child:{exitCode:1,signalCode:null}}]) {
    worker.active=state;await assert.rejects(worker.action(request),error=>error.code==='recording_required');assert.equal(clicks,0);
  }
  await assert.rejects(worker.action({...request,recording_run_id:'../../run'}));assert.equal(clicks,0);
  worker.active=active();await worker.action(request);assert.equal(clicks,1);
  worker.active=null;await worker.action({args:['click','#save']});assert.equal(clicks,2);
});
test('recording ending during an action reports ambiguity without retrying the mutation', async () => {
  const worker=new Worker({preset:'phone'});const run='ev_12345678-1234-1234-1234-123456789abc';let clicks=0;
  worker.active={manifest:{id:run,status:'recording'},child:{exitCode:null,signalCode:null}};
  worker.page={locator:()=>({click:async()=>{clicks++;worker.active.stopReason='max_duration';}})};
  await assert.rejects(worker.action({args:['click','#save'],recording_run_id:run}),error=>error.code==='recording_interrupted'&&error.message.includes('may have completed'));
  assert.equal(clicks,1);
});

test('fresh owned browser profiles disable native password and autofill prompts before launch', async () => {
  const fs=require('node:fs/promises');const os=require('node:os');const path=require('node:path');
  const {prepareProfile}=require('../worker.cjs');const root=await fs.mkdtemp(path.join(os.tmpdir(),'rb-profile-'));
  try {
    const profile=await prepareProfile(root);const file=path.join(profile,'Default','Preferences');
    assert.deepEqual(JSON.parse(await fs.readFile(file,'utf8')), {credentials_enable_service:false,profile:{password_manager_leak_detection:false},autofill:{profile_enabled:false,credit_card_enabled:false}});
    assert.equal((await fs.stat(file)).mode & 0o777,0o600);
    await assert.rejects(prepareProfile(root));
  } finally {await fs.rm(root,{recursive:true,force:true});}
});
