'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const http = require('node:http');
const crypto = require('node:crypto');
const {spawn, execFile} = require('node:child_process');
const {promisify} = require('node:util');
const exec = promisify(execFile);
const {PRESETS} = require('../worker.cjs');
const sleep = ms => new Promise(r=>setTimeout(r,ms));
function request(root, method, values={}) {
  return new Promise((resolve,reject)=>{
    const socket=net.createConnection(path.join(root,'control.sock'));
    let output='';
    socket.setTimeout(45000,()=>socket.destroy(new Error('request timeout')));
    socket.on('error',reject);
    socket.on('connect',()=>socket.write(JSON.stringify({request_id:crypto.randomUUID(),method,...values})+'\n'));
    socket.on('data',chunk=>{output+=chunk; if(output.includes('\n')) {socket.end();resolve(JSON.parse(output));}});
  });
}
async function ok(root, method, values) {const response=await request(root,method,values);assert.equal(response.ok,true,JSON.stringify(response));return response.data;}
async function start(preset) {
  const root=await fs.mkdtemp(path.join(os.tmpdir(),'rb-browser-'));
  const session='bs_'+crypto.randomUUID();
  const child=spawn(process.execPath,[path.join(__dirname,'../worker.cjs'),'--root',root,'--session',session,'--preset',preset],{stdio:['ignore','ignore','pipe']});
  let stderr=''; child.stderr.on('data',b=>stderr+=b);
  const done=new Promise(resolve=>child.once('close',resolve));
  for(let i=0;i<150;i++) {
    if(child.exitCode!==null) throw new Error('Worker failed: '+stderr);
    try {await fs.stat(path.join(root,'control.sock'));return {root,child,done,session};} catch {}
    await sleep(100);
  }
  child.kill('SIGTERM');await done;throw new Error('Worker readiness timeout: '+stderr);
}
async function cleanup(worker) {
  if(worker.child.exitCode===null) {worker.child.kill('SIGTERM');await worker.done;}
  await fs.rm(worker.root,{recursive:true,force:true});
}
const live=process.env.REPOBOX_BROWSER_LIVE==='1';
for(const preset of ['phone','laptop']) test(`live ${preset}: persistent calls, native raster and actual recorded click`, {skip:!live,timeout:120000}, async()=>{
  const server=http.createServer((req,res)=>{res.setHeader('Content-Type','text/html');res.end('<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1"><style>body{margin:0;background:white;height:1800px}button{position:absolute;top:80px;left:20px;width:100px;height:60px;border:0;background:rgb(255,0,0);color:white}input{position:absolute;top:180px;left:20px}#motion{position:absolute;top:300px;width:40px;height:40px;background:blue}</style><i style="position:fixed;left:0;top:0;width:8px;height:8px;background:rgb(255,0,0)"></i><i style="position:fixed;right:0;top:0;width:8px;height:8px;background:rgb(0,0,255)"></i><i style="position:fixed;left:0;bottom:0;width:8px;height:8px;background:rgb(0,255,0)"></i><i style="position:fixed;right:0;bottom:0;width:8px;height:8px;background:rgb(255,0,255)"></i><button onclick="this.style.background=\'rgb(0,255,0)\';this.textContent=\'Clicked\'">Change</button><input aria-label="Secret"><div id="motion"></div><p id="metrics" style="position:absolute;top:400px"></p><p id="length" style="position:absolute;top:440px"></p><script>document.querySelector("input").addEventListener("input",()=>document.querySelector("#length").textContent=document.querySelector("input").value.length);document.querySelector("#metrics").textContent=[innerWidth,innerHeight,devicePixelRatio].join("x");function f(t){document.querySelector("#motion").style.left=(20+Math.sin(t/100)*10)+"px";requestAnimationFrame(f)}requestAnimationFrame(f)</script>');});
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const worker=await start(preset);
  try {
    const {root}=worker;const p=PRESETS[preset];
    assert.equal((await fs.stat(root)).mode & 0o777,0o700);
    assert.equal((await fs.stat(path.join(root,'control.sock'))).mode & 0o777,0o600);
    await ok(root,'action',{args:['goto',`http://127.0.0.1:${server.address().port}/?token=hidden-token`]});
    assert.ok(!(await ok(root,'action',{args:['get','url']})).text.includes('hidden-token'));
    assert.match((await ok(root,'action',{args:['snapshot']})).text,/Change/);
    assert.equal((await ok(root,'action',{args:['get','text','#metrics']})).text, `${p.width}x${p.height}x${p.device_scale_factor}`);
    const metrics=(await ok(root,'status')).render_metrics;assert.deepEqual(metrics,{inner_width:p.width,inner_height:p.height,device_scale_factor:p.device_scale_factor,screen_width:p.width,screen_height:p.height});
    await ok(root,'action',{args:['fill','label=Secret'],stdin:'é'.repeat(32768)});
    await ok(root,'action',{args:['type','label=Secret'],stdin:'x'.repeat(65536)});
    assert.equal((await ok(root,'action',{args:['get','text','#length']})).text,'98304');
    const run='ev_'+crypto.randomUUID();const started=await ok(root,'record.start',{run_id:run,max_seconds:600});assert.equal(started.status,'recording');
    assert.equal((await request(root,'close')).error.code,'already_recording');
    const refused=await request(root,'action',{args:['click','role=button[name="Change"]'],recording_run_id:'ev_'+crypto.randomUUID()});assert.equal(refused.error.code,'recording_required');
    assert.match((await ok(root,'action',{args:['snapshot']})).text,/Change/);
    await sleep(700);
    const click=await ok(root,'action',{args:['click','role=button[name="Change"]'],recording_run_id:run});assert.equal(click.active_run_id,run);assert.equal(click.recording,true);
    assert.match((await ok(root,'action',{args:['snapshot']})).text,/Clicked/);
    await ok(root,'action',{args:['fill','label=Secret'],stdin:'secret-never-echo'});
    assert.ok(!JSON.stringify(await ok(root,'action',{args:['snapshot']})).includes('secret-never-echo'));
    await ok(root,'record.annotate',{run_id:run,text:'Verified <not HTML>',duration_ms:300});
    await sleep(700);
    const shot=await ok(root,'record.screenshot',{run_id:run,label:'é'.repeat(250)});assert.equal(shot.artifacts.length,1);assert.equal(shot.artifacts[0].label,'é'.repeat(250));
    const manifest=await ok(root,'record.stop',{run_id:run});assert.equal(manifest.status,'complete');assert.equal(manifest.stop_reason,'stopped');
    assert.deepEqual(await ok(root,'record.view',{run_id:run}),manifest);
    for(const artifact of manifest.artifacts) {
      assert.equal(artifact.width,p.width*p.device_scale_factor);assert.equal(artifact.height,p.height*p.device_scale_factor);
      const artifactPath=path.join(root,'runs',run,artifact.filename);
      // Four page-owned colored corner markers prove the capture has neither browser chrome nor padding.
      for(const [right,bottom,color] of [[false,false,[255,0,0]],[true,false,[0,0,255]],[false,true,[0,255,0]],[true,true,[255,0,255]]]) {
        const x=right?artifact.width-4*p.device_scale_factor:2*p.device_scale_factor;
        const y=bottom?artifact.height-4*p.device_scale_factor:2*p.device_scale_factor;
        const {stdout:pixel}=await exec('ffmpeg',['-v','error','-i',artifactPath,'-vf',`crop=2:2:${x}:${y},scale=1:1`,'-frames:v','1','-f','rawvideo','-pix_fmt','rgb24','-'],{encoding:'buffer',maxBuffer:1024});
        for(let channel=0;channel<3;channel++) assert.ok(Math.abs(pixel[channel]-color[channel])<35, `${artifact.kind} page corner ${right}/${bottom} mismatch: ${[...pixel]} expected ${color}`);
      }
      const bytes=await fs.readFile(artifactPath);assert.equal(bytes.length,artifact.bytes);assert.equal(crypto.createHash('sha256').update(bytes).digest('hex'),artifact.sha256);
    }
    const video=path.join(root,'runs',run,'video.mp4');
    const {stdout:probe}=await exec('ffprobe',['-v','error','-select_streams','v:0','-count_frames','-show_entries','stream=codec_name,r_frame_rate,nb_read_frames','-of','json',video]);
    const stream=JSON.parse(probe).streams[0];assert.equal(stream.codec_name,'h264');assert.equal(stream.r_frame_rate,'30/1');assert.ok(Number(stream.nb_read_frames)>20);
    // Sample a stationary patch inside the real button: red before the click, green after it.
    const dpr=p.device_scale_factor;
    const {stdout:pixels}=await exec('ffmpeg',['-v','error','-i',video,'-vf',`crop=${8*dpr}:${8*dpr}:${25*dpr}:${85*dpr},scale=1:1`,'-f','rawvideo','-pix_fmt','rgb24','-'],{encoding:'buffer',maxBuffer:1024*1024});
    let red=false,green=false;for(let i=0;i<pixels.length;i+=3){red ||= pixels[i]>180&&pixels[i+1]<70;green ||= pixels[i]<70&&pixels[i+1]>180;}assert.ok(red&&green,'video must contain both states of the performed click');
    await ok(root,'close');await worker.done;
  } finally {await cleanup(worker);await new Promise(resolve=>server.close(resolve));}
});
test('live max duration and worker interruption finalize with explicit status', {skip:!live,timeout:60000}, async()=>{
  const worker=await start('phone');
  try {
    const run='ev_'+crypto.randomUUID();await ok(worker.root,'record.start',{run_id:run,max_seconds:1});
    let manifest;for(let i=0;i<100;i++){manifest=await ok(worker.root,'record.view',{run_id:run});if(manifest.status!=='recording')break;await sleep(100);}
    assert.equal(manifest.status,'complete');assert.equal(manifest.stop_reason,'max_duration');
    assert.deepEqual(await ok(worker.root,'record.stop',{run_id:run}),manifest);
    const interrupted='ev_'+crypto.randomUUID();await ok(worker.root,'record.start',{run_id:interrupted,max_seconds:20});worker.child.kill('SIGTERM');await worker.done;
    const incomplete=JSON.parse(await fs.readFile(path.join(worker.root,'runs',interrupted,'manifest.json'),'utf8'));assert.equal(incomplete.status,'incomplete');assert.equal(incomplete.stop_reason,'worker_interrupted');
  } finally {await cleanup(worker);}
});

test('live login navigation does not put a native save-password bubble over page pixels', {skip:!live,timeout:60000}, async()=>{
  const server=http.createServer((req,res)=>{
    if(req.method==='POST') {req.resume();req.on('end',()=>{res.writeHead(303,{Location:'/signed-in','Set-Cookie':'fixture=logged-in; Path=/; HttpOnly'});res.end();});return;}
    res.setHeader('Content-Type','text/html');
    if(req.url==='/signed-in') {res.end('<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1"><style>html,body{margin:0;width:100%;height:100%;background:rgb(18,130,80)}h1{position:absolute;top:30px;left:30px;color:white}</style><h1>Signed in</h1>');return;}
    res.end('<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1"><form action="/login" method="POST"><label>Username<input name="username" autocomplete="username"></label><label>Password<input name="password" type="password" autocomplete="current-password"></label><button type="submit">Sign in</button></form>');
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const worker=await start('laptop');
  try {
    await ok(worker.root,'action',{args:['goto',`http://127.0.0.1:${server.address().port}/`]});
    await ok(worker.root,'action',{args:['fill','label=Username'],stdin:'capture-fixture-user'});
    await ok(worker.root,'action',{args:['fill','label=Password'],stdin:'fixture-only-not-a-real-secret'});
    await ok(worker.root,'action',{args:['click','role=button[name="Sign in"]']});
    await ok(worker.root,'action',{args:['wait','text=Signed in']});await sleep(1500);
    const run='ev_'+crypto.randomUUID();await ok(worker.root,'record.start',{run_id:run,max_seconds:10});
    const captured=await ok(worker.root,'record.screenshot',{run_id:run});const image=captured.artifacts[0];
    if(process.env.REPOBOX_CAPTURE_DEBUG) await fs.copyFile(path.join(worker.root,'runs',run,image.filename),process.env.REPOBOX_CAPTURE_DEBUG);
    const {stdout:pixels}=await exec('ffmpeg',['-v','error','-i',path.join(worker.root,'runs',run,image.filename),'-vf','crop=800:700:2080:0,scale=8:7','-frames:v','1','-f','rawvideo','-pix_fmt','rgb24','-'],{encoding:'buffer',maxBuffer:4096});
    for(let i=0;i<pixels.length;i+=3) for(let channel=0;channel<3;channel++) assert.ok(Math.abs(pixels[i+channel]-[18,130,80][channel])<=8,`native browser UI must not cover the signed-in page: ${[...pixels.slice(i,i+3)]}`);
    await ok(worker.root,'record.stop',{run_id:run});await ok(worker.root,'close');await worker.done;
    const preferences=JSON.parse(await fs.readFile(path.join(worker.root,'profile','Default','Preferences'),'utf8'));
    assert.equal(preferences.credentials_enable_service,false);assert.equal(preferences.profile.password_manager_leak_detection,false);
    assert.equal(preferences.autofill.profile_enabled,false);assert.equal(preferences.autofill.credit_card_enabled,false);
  } finally {await cleanup(worker);await new Promise(resolve=>server.close(resolve));}
});
