#!/usr/bin/env node
// Runs the shipped inline UI against a DOM and fake API; no real node mutations.
// Pass a separately installed jsdom module directory as argv[2].
'use strict';
const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const {JSDOM,VirtualConsole}=require(process.argv[2]||'jsdom');
const html=fs.readFileSync(path.join(__dirname,'../service-navigation.html'),'utf8');
const navigation=JSON.parse(html.match(/<script id="navigation-data" type="application\/json">([\s\S]*?)<\/script>/)[1]);
const intervals=new Map(),errors=[],passed=[];
let nextTimer=1,focused=true,hidden=false,stateReads=0,lastPreview=null,catalogReads=0,holdCatalog=false,releaseCatalog=null,previewError=false,allowApplyFixture=false,apiCalls=0;
const peers=[...new Set(navigation.services.filter(s=>s.remote).map(s=>s.peerNodeId))];
const peerKeys=new Map(peers.map((id,n)=>[id,81001+n]));
const fixturePrivateMarker='fixture-'+'only-sensitive';
const normalNodes=peers.map((id,n)=>({id,label:n?'Windows':'Ubuntu',peerKey:peerKeys.get(id),phase:'connected',rttMs:10,mappings:1}));
const diagnosticNow=Date.now();
const liveLogEntries=[
 {id:2,timestampMs:diagnosticNow-1000,peer:peers[0],peerKey:peerKeys.get(peers[0]),generation:2,connectionId:1234567897002,level:'info',message:'实时消息 A'},
 {id:1,timestampMs:diagnosticNow-2000,peer:peers[1],peerKey:peerKeys.get(peers[1]),generation:1,connectionId:7001,level:'warn',message:'实时消息 B'}
];
const historyPageOne=[
 {id:9,timestampMs:diagnosticNow-1000,peer:peerKeys.get(peers[0]),generation:3,connectionId:709,stage:'forward_bridge',outcome:'ready',metrics:{rule:12,inbound:true,outbound:true,tls:true,relayConfigured:false,elapsedMs:42,rttUs:1250},message:'fixture-message',path:'/fixture-path'},
 {id:8,timestampMs:diagnosticNow-2000,peer:peerKeys.get(peers[1]),generation:2,connectionId:708,stage:'forward_open',outcome:'failed',metrics:{rule:4,cause:'target_unavailable'}},
 {id:7,timestampMs:diagnosticNow-3600000,peer:peerKeys.get(peers[0]),generation:2,connectionId:707,stage:'listener',outcome:'failed',metrics:{osError:-1,cause:'incoming_timeout',ipv4:2,ipv6:1,mtu:1200,lostPackets:1,sentPackets:5,address:fixturePrivateMarker,password:fixturePrivateMarker}},
 {id:6,timestampMs:diagnosticNow-4000,peer:null,generation:null,connectionId:null,stage:'overflow',outcome:'failed',metrics:{count:2}},
 {id:5,timestampMs:diagnosticNow-5000,peer:peerKeys.get(peers[0]),generation:1,connectionId:705,stage:'negotiation',outcome:'timeout',metrics:{elapsedMs:1500,cause:'negotiation_timeout'}}
];
const historyPageTwo=[
 {id:4,timestampMs:diagnosticNow-1200000,peer:peerKeys.get(peers[1]),generation:1,connectionId:704,stage:'authorization',outcome:'rejected',metrics:{cause:'authorization_failed',token:fixturePrivateMarker}},
 {id:3,timestampMs:diagnosticNow-1300000,peer:peerKeys.get(peers[0]),generation:1,connectionId:703,stage:'transport',outcome:'direct',metrics:{family:'ipv6',route:2,elapsedMs:37,relayConfigured:true}},
 {id:2,timestampMs:diagnosticNow-1400000,peer:peerKeys.get(peers[1]),generation:1,connectionId:702,stage:'heartbeat',outcome:'ready',metrics:{rttUs:850}},
 {id:1,timestampMs:diagnosticNow-1500000,peer:peerKeys.get(peers[0]),generation:1,connectionId:null,stage:'http_probe',outcome:'failed',metrics:{httpStatus:503,body:fixturePrivateMarker}}
];
let logRequests=0,captureCalls=[],historyCalls=[],captureFixture={active:false,remainingSeconds:0,dropped:0,file:null};
let activeNavigation=navigation,activeNodes=normalNodes;
const consoleSink=new VirtualConsole();
consoleSink.on('jsdomError',e=>{if(e.type==='unhandled-exception'||/Uncaught/.test(e.message))errors.push(e)});
const dom=new JSDOM(html,{url:'http://127.0.0.1:3001/',runScripts:'dangerously',pretendToBeVisual:true,virtualConsole:consoleSink,beforeParse(window){
 Object.defineProperty(window.document,'hidden',{configurable:true,get:()=>hidden});
 Object.defineProperty(window.document,'hasFocus',{configurable:true,value:()=>focused});
 window.matchMedia=query=>({matches:false,media:query,addEventListener(){},removeEventListener(){}});
 window.HTMLElement.prototype.scrollIntoView=function(){};
 window.confirm=()=>{throw Error('Native confirmation dialogs must not be used')};
 window.setInterval=(fn,ms)=>{const id=nextTimer++;intervals.set(id,{fn,ms});return id};
 window.clearInterval=id=>intervals.delete(id);
 window.fetch=async(url,options={})=>{
  apiCalls++;
  if(url==='/api/navigation/bootstrap')return {ok:true,status:200,json:async()=>({token:'test-session'})};
  if(url==='/api/navigation/catalog'){
   catalogReads++;if(holdCatalog)await new Promise(resolve=>{releaseCatalog=resolve});
   return {ok:true,status:200,json:async()=>({result:{editableTarget:JSON.parse(options.body).peer===peers[0],services:[{id:'preview-service',name:'Preview service',target:'127.0.0.1:8080'}]}})};
  }
  if(url==='/api/navigation/preview'){
   lastPreview=JSON.parse(options.body);
   return previewError?{ok:false,status:400,json:async()=>({error:{code:'validation',message:'测试：本机端口已被占用'}})}:{ok:true,status:200,json:async()=>({result:{plan:'preview-only',changes:['Preview only'],warnings:[]}})};
  }
  if(url==='/api/navigation/apply'&&allowApplyFixture)return {ok:true,status:200,json:async()=>({result:{message:'Fixture save complete',warnings:[]}})};
  if(url==='/api/navigation/logs'){
   logRequests++;
   return {ok:true,status:200,json:async()=>({result:{epoch:'a'.repeat(32),cursor:2,gap:false,more:false,entries:liveLogEntries,capture:{...captureFixture},history:{failed:false,dropped:2}}})};
  }
  if(url==='/api/navigation/diagnostic_history'){
   const body=JSON.parse(options.body);historyCalls.push(body);
   return {ok:true,status:200,json:async()=>({result:{entries:body.before?historyPageTwo:historyPageOne,more:!body.before,skippedSegments:1,...(body.before?{}:{capture:{...captureFixture},history:{failed:false,dropped:0}})}})};
  }
  if(url==='/api/navigation/start_diagnostics'){
   const body=JSON.parse(options.body);captureCalls.push(['start',body]);
   captureFixture={active:true,remainingSeconds:body.seconds,dropped:0,file:'capture-fixture.jsonl'};
   return {ok:true,status:200,json:async()=>({result:{...captureFixture}})};
  }
  if(url==='/api/navigation/stop_diagnostics'){
   const body=JSON.parse(options.body);captureCalls.push(['stop',body]);
   captureFixture={active:false,remainingSeconds:0,dropped:1,file:'capture-fixture.jsonl',records:7,reason:'stopped'};
   return {ok:true,status:200,json:async()=>({result:{...captureFixture}})};
  }
  assert.equal(url,'/api/navigation/state','DOM checks must never issue a mutation');
  stateReads++;
  return {ok:true,status:200,json:async()=>({result:{navigation:activeNavigation,revision:28,checkedAt:new Date(Date.UTC(2026,10,7,9,0,stateReads)).toISOString(),agent:{available:true,running:true,activeStreams:3,diagnostics:Array(32).fill('信令心跳已确认'),signal:'online'},rules:activeNavigation.services.filter(s=>s.remote).map(s=>({id:s.id,listening:true,peer_ready:true})),nodes:activeNodes,remoteConfigAvailable:false,errors:[],history:[]}})};
 };
}});
const {window}=dom,document=window.document;
const ui=id=>document.getElementById(id);
async function flush(){for(let i=0;i<8;i++)await new Promise(resolve=>setImmediate(resolve))}
async function check(name,fn){await fn();assert.equal(errors.length,0,errors.map(e=>e.message).join('\n'));passed.push(name);console.log('PASS '+name)}
function enable(){focused=true;hidden=false;ui('manage-monitor').checked=true;ui('manage-monitor').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(ui('manage-monitor').checked,true);assert.equal(intervals.size,1);return [...intervals.values()][0].fn}
function assertStopped(){assert.equal(ui('manage-monitor').checked,false);assert.equal(intervals.size,0)}
function filterButton(value){return [...ui('filters').querySelectorAll('.tab')].find(button=>button.dataset.filter===value)}
const ubuntuPeer=navigation.services.find(s=>s.serviceId==='ubuntu-admin').peerNodeId;
const windowsPeer=navigation.services.find(s=>s.remoteLabel==='远端 Windows').peerNodeId;
function isNodeService(s){return s.serviceId==='ubuntu-admin'||s.serviceId==='mac-admin'}
function peerTabs(){return [...ui('peer-filters').querySelectorAll('[role="tab"]')]}
function peerButton(peer){return peerTabs().find(button=>button.dataset.peer===peer)}
function visibleServices(){return [...ui('services').querySelectorAll('.card')].map(card=>navigation.services.find(s=>s.id===card.dataset.ruleId))}
function assertVisiblePeer(peer){const expected=navigation.services.filter(s=>!isNodeService(s)&&s.peerNodeId===peer);assert.deepEqual(visibleServices().map(s=>s.id).sort(),expected.map(s=>s.id).sort())}
function hostFixture(host){
 const alpha='node-alpha-42',beta='node-beta-77';
 const ordinary=navigation.services.find(service=>service.remote&&!isNodeService(service));
 const remoteAdmin=navigation.services.find(service=>service.serviceId==='ubuntu-admin');
 const localBase=navigation.services.find(service=>service.serviceId==='mac-admin');
 const services=[
  {...ordinary,id:'alpha-smb',serviceId:'alpha-smb',title:'共享目录',name:'共享目录',description:'在 Finder 中按 ⌘K，将共享地址粘贴到「连接服务器」。',category:'文件',protocol:'smb',url:'smb://127.0.0.1:2445',listen:'127.0.0.1:2445',target:'127.0.0.1:445',remoteLabel:'远端 Baseline Alpha',peerNodeId:alpha,remote:true},
  {...ordinary,id:'alpha-unknown',serviceId:'alpha-unknown',title:'自定义协议',name:'自定义协议',description:'未知协议只复制地址。',category:'其他',protocol:'custom',url:'custom://127.0.0.1:2450',listen:'127.0.0.1:2450',target:'127.0.0.1:450',remoteLabel:'远端 Baseline Alpha',peerNodeId:alpha,remote:true},
  {...ordinary,id:'beta-rdp',serviceId:'beta-rdp',title:'远程桌面',name:'远程桌面',description:'在 Mac 的 Windows App 中添加电脑。',category:'应用',protocol:'rdp',url:'127.0.0.1:3389',listen:'127.0.0.1:3389',target:'127.0.0.1:3389',remoteLabel:'远端 Baseline Beta',peerNodeId:beta,remote:true},
  {...remoteAdmin,id:'remote-admin',serviceId:'remote-admin',title:'Baseline Alpha · 节点管理',name:'Baseline Alpha 管理',remoteLabel:'远端 Baseline Alpha',peerNodeId:alpha,remote:true},
  {...localBase,id:host.localAdminId,serviceId:host.localAdminId,title:'本机 Mac · 节点管理',name:'Mac Veytrane 管理',description:'配置这台 Mac 的监听端口。',remote:false}
 ];
 delete services[4].category;
 return {
  alpha,beta,
  navigation:{...navigation,host,updatedAt:navigation.updatedAt,services},
  nodes:[
   {id:alpha,label:'Office Linux',phase:'connected',rttMs:8,mappings:2},
   {id:beta,label:'Media Build',phase:'connected',rttMs:12,mappings:1}
  ]
 };
}
async function hostScenario({name,host,hostSource,bootstrapHost=null,assertEditable=true}){
 const fixture=hostFixture(host),scenarioErrors=[],sink=new VirtualConsole();
 let requests=0;
 sink.on('jsdomError',error=>{if(error.type==='unhandled-exception'||/Uncaught/.test(error.message))scenarioErrors.push(error)});
 const stateResult={navigation:hostSource==='navigation'?{...fixture.navigation,host}:fixture.navigation,revision:41,checkedAt:new Date(Date.UTC(2026,10,14,2,0,0)).toISOString(),agent:{available:true,running:true,activeStreams:2,diagnostics:[],signal:'online'},rules:fixture.navigation.services.filter(service=>service.remote).map(service=>({id:service.id,listening:true,peer_ready:true})),nodes:fixture.nodes,remoteConfigAvailable:true,errors:[],history:[]};
 if(hostSource==='host')stateResult.host=host;
 if(hostSource==='baseline')stateResult.baseline={host,navigation:fixture.navigation};
 const dom=new JSDOM(html,{url:'http://127.0.0.1:3001/',runScripts:'dangerously',pretendToBeVisual:true,virtualConsole:sink,beforeParse(window){
  window.matchMedia=query=>({matches:false,media:query,addEventListener(){},removeEventListener(){}});
  window.HTMLElement.prototype.scrollIntoView=function(){};
  window.fetch=async(url,options={})=>{
   requests++;
   if(url==='/api/navigation/bootstrap')return {ok:true,status:200,json:async()=>({token:'host-scenario-token',host:bootstrapHost||host})};
   if(url==='/api/navigation/catalog')return {ok:true,status:200,json:async()=>({result:{editableTarget:JSON.parse(options.body).peer===fixture.alpha,services:[{id:'catalog-service',name:'Catalog service',target:'127.0.0.1:8080'}]}})};
   assert.equal(url,'/api/navigation/state','host scenarios must never mutate navigation');
   return {ok:true,status:200,json:async()=>({result:stateResult})};
  };
 }});
 try{
  await flush();
  const d=dom.window.document,get=id=>d.getElementById(id),tabs=()=>[...get('peer-filters').querySelectorAll('[role="tab"]')];
  assert.equal(scenarioErrors.length,0,scenarioErrors.map(error=>error.message).join('\n'));
  assert.match(get('page-intro').textContent,new RegExp(host.name));
  assert.match(get('footer-route').textContent,new RegExp(host.name));
  assert.match(get('mapping-local-name').textContent,new RegExp(host.name));
  assert.equal(get('mapping-port').getAttribute('aria-label'),host.name+' 本机监听端口');
  assert.match(get('manage-nodes').querySelector('.node-signal strong').textContent,new RegExp(host.name));
  assert.match(get('manage-connection').title,new RegExp(host.name));
  assert.equal(get('manage-monitor').checked,false);
  assert.deepEqual(tabs().map(tab=>tab.querySelector('span:not(.peer-tab-icon):not(.group-count)').textContent),['Office Linux → '+host.name,'Media Build → '+host.name]);
  assert.match(d.querySelector('[data-service-id="alpha-smb"] .service-description').textContent,/系统文件客户端/);
  assert.doesNotMatch(d.querySelector('[data-service-id="alpha-smb"]').textContent,/Finder|⌘K/);
  const unknownCard=d.querySelector('[data-service-id="alpha-unknown"]');
  assert.equal(unknownCard.querySelector('.actions .primary').textContent,'复制地址');
  const localCard=d.querySelector('#node-services .node-local');
  assert.ok(localCard);assert.match(localCard.querySelector('h3').textContent,new RegExp(host.name));
  assert.equal(localCard.querySelector('.actions .primary').href,host.adminUrl);
  localCard.querySelector('.service-extra').open=true;
  assert.doesNotMatch(localCard.textContent,/pbcopy|Finder|⌘K|⌘V|Mac RustDesk|Mac 的 Windows App/);
  if(host.tokenCommand){assert.equal(localCard.querySelector('.token-help pre code').textContent,host.tokenCommand);assert.match(localCard.textContent,/Ctrl\+V/)}
  else assert.match(localCard.textContent,/请从对应的本机节点管理界面获取/);
  const visibleText=['navigation-management','node-services','connection-workspace'].map(id=>get(id).textContent).join('\n');
  assert.doesNotMatch(visibleText,/\bMac\b|pbcopy|Finder|⌘K|⌘V|Mac RustDesk|Mac 的 Windows App/);
  tabs()[0].click();get('manage-add').click();await flush();
  assert.match(get('editor-title').textContent,new RegExp('Office Linux.*'+host.name));
  assert.equal(get('mapping-route-destination-label').textContent,host.name);
  assert.equal(get('mapping-mode-new').disabled,!assertEditable);
  if(assertEditable)assert.equal(get('mapping-target-wrap').hidden,false);
  get('editor-close').click();
  tabs()[1].click();get('manage-add').click();await flush();
  assert.doesNotMatch(d.querySelector('[data-service-id="beta-rdp"] .service-description').textContent,/Mac|Windows App/);
  assert.equal(get('mapping-mode-new').disabled,true);
  assert.equal(get('mapping-target-wrap').hidden,true);
  get('editor-close').click();
  get('management-tools').open=true;get('manage-restart').click();
  assert.match(get('manage-confirm-title').textContent,new RegExp(host.name));
  assert.match(get('manage-confirm-text').textContent,new RegExp(host.name));
  get('manage-confirm-cancel').click();
  assert.ok(requests>=4);
  passed.push(name);console.log('PASS '+name);
 }finally{dom.window.close()}
}
(async()=>{
 try{
  await flush();
  await check('connects with monitoring off by default',()=>{assert.equal(ui('manage-add').disabled,false);assertStopped();assert.equal(stateReads,1)});
  await check('machine tabs isolate every service category while node management stays above them',()=>{
   assert.equal(peerTabs().length,2);
   assert.match(peerButton(ubuntuPeer).textContent,/Ubuntu.*Mac/);
   assert.match(peerButton(windowsPeer).textContent,/Windows.*Mac/);
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assertVisiblePeer(ubuntuPeer);
   assert.equal(ui('node-services').querySelectorAll('.card').length,2);
   assert.ok(ui('node-services').compareDocumentPosition(ui('peer-filters'))&window.Node.DOCUMENT_POSITION_FOLLOWING);
   peerButton(windowsPeer).click();assertVisiblePeer(windowsPeer);
   assert.equal(ui('node-services').querySelectorAll('.card').length,2);
   assert.equal(filterButton('节点管理'),undefined);
   peerButton(ubuntuPeer).click();assertVisiblePeer(ubuntuPeer);
  });
  await check('machine switching resets category and search and never mixes peers',()=>{
   filterButton('应用').click();
   assert.ok(visibleServices().every(s=>s.peerNodeId===ubuntuPeer&&s.category==='应用'));
   assert.equal(ui('services').querySelectorAll('.service-group').length,1);
   ui('search').value='streamdesk-wsl';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   assert.equal(visibleServices().length,0);
   assert.equal(ui('node-services').querySelectorAll('.card').length,2);
   peerButton(windowsPeer).click();
   assert.equal(ui('search').value,'');
   assert.equal(filterButton('全部').getAttribute('aria-pressed'),'true');
   assertVisiblePeer(windowsPeer);
   ui('search').value='streamdesk-wsl';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   assert.equal(visibleServices().length,3);
   assert.ok(visibleServices().every(s=>s.peerNodeId===windowsPeer));
   peerButton(ubuntuPeer).click();assertVisiblePeer(ubuntuPeer);
  });
  await check('machine tabs support keyboard navigation and retain selection across status refresh',async()=>{
   peerButton(ubuntuPeer).dispatchEvent(new window.KeyboardEvent('keydown',{key:'ArrowRight',bubbles:true}));
   assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
   assert.equal(document.activeElement,peerButton(windowsPeer));
   assertVisiblePeer(windowsPeer);
   ui('manage-refresh').click();await flush();
   assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
   assertVisiblePeer(windowsPeer);
   peerButton(windowsPeer).dispatchEvent(new window.KeyboardEvent('keydown',{key:'Home',bubbles:true}));
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assert.equal(document.activeElement,peerButton(ubuntuPeer));
   assertVisiblePeer(ubuntuPeer);
  });
  await check('activating a device tab preserves focus on that device',()=>{
   peerButton(windowsPeer).focus();peerButton(windowsPeer).click();
   assert.equal(document.activeElement,peerButton(windowsPeer));
   peerButton(ubuntuPeer).focus();peerButton(ubuntuPeer).click();
   assert.equal(document.activeElement,peerButton(ubuntuPeer));
  });
  await check('activating a category preserves focus on that category',()=>{
   filterButton('应用').focus();filterButton('应用').click();
   assert.equal(document.activeElement,filterButton('应用'));
   filterButton('全部').focus();filterButton('全部').click();
   assert.equal(document.activeElement,filterButton('全部'));
  });
  await check('foreground status updates retain a focused category without stealing search focus',async()=>{
   const tick=enable();filterButton('全部').focus();tick();await flush();
   assert.equal(document.activeElement,filterButton('全部'));
   ui('search').focus();tick();await flush();assert.equal(document.activeElement,ui('search'));
   ui('manage-monitor').checked=false;ui('manage-monitor').dispatchEvent(new window.Event('change',{bubbles:true}));assertStopped();
  });
  await check('find services moves keyboard focus directly to search',()=>{
   ui('find-services').focus();ui('find-services').click();
   assert.equal(document.activeElement,ui('search'));
  });
  await check('search scope and result status follow the selected remote device',()=>{
   peerButton(windowsPeer).click();
   assert.match(ui('search').placeholder,/Windows/);
   assert.match(ui('search').getAttribute('aria-label'),/Windows/);
   const status=ui('service-results-status');
   assert.equal(status.getAttribute('role'),'status');assert.equal(status.getAttribute('aria-live'),'polite');
   assert.match(status.textContent,/Windows/);
   ui('search').value='streamdesk-wsl';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   assert.equal(visibleServices().length,3);assert.match(status.textContent,/3\s*\/\s*6/);
   peerButton(ubuntuPeer).click();
   assert.match(ui('search').placeholder,/Ubuntu/);assert.match(status.textContent,/Ubuntu/);
  });
  await check('empty search can explicitly move the same query to another machine',()=>{
   filterButton('应用').click();ui('search').value='streamdesk-wsl';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   assert.equal(visibleServices().length,0);assert.match(ui('services').textContent,/Ubuntu/);
   const other=ui('services').querySelector('[data-search-peer="'+windowsPeer+'"]');assert.ok(other);other.click();
   assert.equal(ui('search').value,'streamdesk-wsl');assert.equal(filterButton('全部').getAttribute('aria-pressed'),'true');
   assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
   assert.equal(visibleServices().length,3);assert.ok(visibleServices().every(s=>s.peerNodeId===windowsPeer));
   assert.equal(document.activeElement,ui('search'));
   peerButton(ubuntuPeer).click();assert.equal(ui('search').value,'');
  });
  await check('empty search renders user text safely and clears both search and category',()=>{
   filterButton('应用').click();const query='<img src=x onerror="alert(1)">';ui('search').value=query;
   ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   assert.equal(ui('services').querySelector('img'),null);assert.ok(ui('services').textContent.includes(query));
   ui('clear-service-filters').click();
   assert.equal(ui('search').value,'');assert.equal(filterButton('全部').getAttribute('aria-pressed'),'true');
   assertVisiblePeer(ubuntuPeer);assert.equal(document.activeElement,ui('search'));
  });
  await check('unchanged status refresh does not repeat live search-result announcements',async()=>{
   const changes=[],observer=new window.MutationObserver(records=>changes.push(...records));
   observer.observe(ui('service-results-status'),{childList:true,characterData:true,subtree:true});
   try{ui('manage-refresh').click();await flush();assert.equal(changes.length,0)}
   finally{observer.disconnect()}
  });
  await check('adding a mapping starts with the machine selected in the tabs',async()=>{
   peerButton(windowsPeer).click();ui('manage-add').click();await flush();
   assert.equal(ui('mapping-peer').value,windowsPeer);
   assert.equal(ui('mapping-peer').disabled,true);
   assert.match(ui('editor-title').textContent,/Windows.*Mac/);
   assert.ok(ui('mapping-editor').contains(document.activeElement));assert.equal(document.activeElement.disabled,false);
   ui('editor-close').click();peerButton(ubuntuPeer).click();
  });
  await check('global status actions and direction-specific connection work have distinct scopes',()=>{
   const workspace=ui('connection-workspace');assert.ok(workspace);
   for(const id of ['peer-filters','filters','search','manage-add','mapping-editor','services','connection-message'])assert.ok(workspace.contains(ui(id)),id);
   assert.ok(ui('navigation-management').contains(ui('manage-refresh')));
   assert.equal(ui('navigation-management').contains(ui('mapping-editor')),false);
   assert.equal(workspace.contains(ui('node-services')),false);
   assert.match(ui('manage-add').textContent,/新建端口连接/);
   peerButton(windowsPeer).click();assert.match(ui('manage-add').getAttribute('aria-label'),/Windows.*Mac/);
   peerButton(ubuntuPeer).click();assert.match(ui('manage-add').getAttribute('aria-label'),/Ubuntu.*Mac/);
  });
  await check('an open draft cannot silently change devices or be replaced by another editor',async()=>{
   ui('manage-add').click();await flush();ui('mapping-name').value='Keep this Ubuntu draft';
   const reads=catalogReads;
   peerButton(windowsPeer).click();
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assert.equal(ui('mapping-peer').value,ubuntuPeer);assert.equal(ui('mapping-name').value,'Keep this Ubuntu draft');
   peerButton(ubuntuPeer).focus();
   peerButton(ubuntuPeer).dispatchEvent(new window.KeyboardEvent('keydown',{key:'ArrowRight',bubbles:true}));
   assert.equal(document.activeElement,peerButton(ubuntuPeer));
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   ui('manage-add').click();
   const another=ui('services').querySelector('.rule-controls>button');assert.ok(another);another.click();
   await flush();assert.equal(catalogReads,reads);assert.equal(ui('mapping-name').value,'Keep this Ubuntu draft');
   ui('editor-close').click();
   assert.equal(ui('mapping-editor').hidden,true);assert.equal(ui('manage-add').disabled,false);
   peerButton(windowsPeer).click();assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
   peerButton(ubuntuPeer).click();
  });
  await check('direction changes through empty-search shortcuts cannot discard an open draft',async()=>{
   ui('manage-add').click();await flush();ui('mapping-name').value='Keep draft during search';
   ui('search').value='unmatched-fixture-search';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   const other=ui('services').querySelector('[data-search-peer="'+windowsPeer+'"]');assert.ok(other);other.click();
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assert.equal(ui('mapping-name').value,'Keep draft during search');
   assert.equal(ui('search').value,'unmatched-fixture-search');
   ui('editor-close').click();ui('clear-service-filters').click();
  });
  await check('moved editor remains disabled during catalog loading and locks the chosen device afterwards',async()=>{
   holdCatalog=true;ui('manage-add').click();await flush();
   try{
    assert.equal(ui('mapping-editor').hidden,false);
    for(const id of ['mapping-name','mapping-port','mapping-peer','mapping-preview'])assert.equal(ui(id).disabled,true,id);
   }finally{holdCatalog=false;releaseCatalog?.();await flush()}
   assert.equal(ui('mapping-name').disabled,false);assert.equal(ui('mapping-peer').disabled,true);
   ui('editor-close').click();assert.equal(document.activeElement,ui('manage-add'));
  });
  await check('preview feedback and errors stay beside the active connection draft',async()=>{
   ui('manage-add').click();await flush();
   ui('mapping-form').dispatchEvent(new window.Event('submit',{cancelable:true,bubbles:true}));await flush();
   assert.equal(ui('mapping-preview-box').hidden,false);assert.match(ui('connection-message').textContent,/检查|确认|预览/);
   const globalMessage=ui('manage-message').textContent;
   previewError=true;
   try{
    ui('mapping-form').dispatchEvent(new window.Event('submit',{cancelable:true,bubbles:true}));await flush();
    assert.match(ui('connection-message').textContent,/端口已被占用/);
    assert.equal(ui('connection-message').classList.contains('error'),true);
    assert.equal(ui('manage-message').textContent,globalMessage);
    assert.equal(ui('mapping-editor').hidden,false);
   }finally{previewError=false;ui('editor-close').click()}
  });
  await check('editing the fixed Ubuntu management mapping selects its direction first',async()=>{
   peerButton(windowsPeer).click();
   const node=ui('node-services').querySelector('[data-service-id="ubuntu-admin"]');
   node.querySelector('.rule-controls>button').click();await flush();
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assert.equal(ui('mapping-peer').value,ubuntuPeer);assert.equal(ui('mapping-peer').disabled,true);
   assert.match(ui('editor-title').textContent,/Ubuntu.*Mac/);assert.equal(ui('mapping-target').disabled,true);
   ui('editor-close').click();
  });
  await check('a service confirmation stays in its connection workspace and cancel sends no mutation',()=>{
   const more=ui('services').querySelector('.rule-controls .popover');more.open=true;
   more.querySelector('.menu-panel button').click();
   assert.equal(ui('manage-confirmation').hidden,false);
   assert.ok(ui('connection-workspace').contains(ui('manage-confirmation')));
   ui('manage-confirm-cancel').click();assert.equal(ui('manage-confirmation').hidden,true);
  });
  await check('a pending service confirmation keeps its device direction until cancelled',()=>{
   const more=ui('services').querySelector('.rule-controls .popover');more.open=true;more.querySelector('.menu-panel button').click();
   peerButton(windowsPeer).click();assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   peerButton(ubuntuPeer).focus();peerButton(ubuntuPeer).dispatchEvent(new window.KeyboardEvent('keydown',{key:'ArrowRight',bubbles:true}));
   assert.equal(document.activeElement,peerButton(ubuntuPeer));assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   ui('search').value='unmatched-fixture-search';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   ui('services').querySelector('[data-search-peer="'+windowsPeer+'"]').click();
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');assert.match(ui('connection-message').textContent,/确认|取消/);
   ui('manage-confirm-cancel').click();peerButton(windowsPeer).click();
   assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');peerButton(ubuntuPeer).click();
  });
  await check('refresh cancels a service confirmation when its device and mapping disappear',async()=>{
   peerButton(windowsPeer).click();
   const more=ui('services').querySelector('.rule-controls .popover');more.open=true;more.querySelector('.menu-panel button').click();
   assert.equal(ui('manage-confirmation').hidden,false);
   activeNodes=normalNodes.filter(n=>n.id!==windowsPeer);activeNavigation={...navigation,services:navigation.services.filter(s=>s.peerNodeId!==windowsPeer)};
   try{
    ui('manage-refresh').click();await flush();assert.equal(ui('manage-confirmation').hidden,true);
    assert.match(ui('connection-message').textContent,/确认.*取消|取消.*确认/);
    const calls=apiCalls;ui('manage-confirm-run').click();await flush();assert.equal(apiCalls,calls,'cancelled confirmation cannot send an action');
    assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   }finally{activeNodes=normalNodes;activeNavigation=navigation;ui('manage-refresh').click();await flush();peerButton(ubuntuPeer).click()}
  });
  await check('a fixed-node card confirmation opens under its actual device direction',()=>{
   peerButton(windowsPeer).click();
   const more=ui('node-services').querySelector('[data-service-id="ubuntu-admin"] .rule-controls .popover');more.open=true;more.querySelector('.menu-panel button').click();
   assert.equal(ui('manage-confirmation').hidden,false);
   assert.equal(peerButton(ubuntuPeer).getAttribute('aria-selected'),'true');
   assert.ok(ui('connection-workspace').contains(ui('manage-confirmation')));
   ui('manage-confirm-cancel').click();
  });
  await check('known devices without ordinary mappings still have a direction and can create a connection',async()=>{
   const emptyPeer='eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee';
   activeNodes=[...normalNodes,{id:emptyPeer,label:'Test Linux',phase:'connected',rttMs:5,mappings:0}];
   activeNavigation={...navigation,services:navigation.services.filter(s=>s.peerNodeId!==ubuntuPeer||isNodeService(s))};
   try{
    ui('manage-refresh').click();await flush();assert.ok(peerButton(ubuntuPeer));peerButton(ubuntuPeer).click();
    assert.equal(visibleServices().length,0);assert.equal(ui('manage-add').disabled,false);
    ui('manage-add').click();await flush();assert.equal(ui('mapping-peer').value,ubuntuPeer);assert.equal(ui('mapping-mode-new').disabled,false);
    ui('editor-close').click();
    assert.ok(peerButton(emptyPeer));peerButton(emptyPeer).click();assert.equal(visibleServices().length,0);
    assert.equal(ui('manage-add').disabled,false);ui('manage-add').click();await flush();
    assert.equal(ui('mapping-peer').value,emptyPeer);assert.equal(ui('mapping-peer').disabled,true);
    ui('editor-close').click();
   }finally{if(!ui('mapping-editor').hidden)ui('editor-close').click();activeNavigation=navigation;activeNodes=normalNodes;ui('manage-refresh').click();await flush();peerButton(ubuntuPeer).click()}
  });
  await check('a disappearing device cannot move an open draft or leave an old preview actionable',async()=>{
   peerButton(windowsPeer).click();ui('manage-add').click();await flush();ui('mapping-name').value='Retain Windows draft';
   ui('mapping-form').dispatchEvent(new window.Event('submit',{cancelable:true,bubbles:true}));await flush();
   assert.equal(ui('mapping-preview-box').hidden,false);
   activeNodes=normalNodes.filter(n=>n.id!==windowsPeer);activeNavigation={...navigation,services:navigation.services.filter(s=>s.peerNodeId!==windowsPeer)};
   try{
    ui('manage-refresh').click();await flush();
    assert.ok(peerButton(windowsPeer));assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
    assert.equal(ui('mapping-peer').value,windowsPeer);assert.equal(ui('mapping-name').value,'Retain Windows draft');
    assert.equal(ui('mapping-preview').disabled,true);assert.equal(ui('mapping-apply').disabled,true);
    assert.equal(ui('mapping-preview-box').hidden,true);
    assert.match(ui('connection-workspace').textContent,/不可管理|无法确认|不再|消失|移除/);
   }finally{
    activeNavigation=navigation;activeNodes=normalNodes;ui('manage-refresh').click();await flush();
    assert.equal(ui('mapping-name').value,'Retain Windows draft');assert.equal(ui('mapping-preview').disabled,false);
    ui('editor-close').click();peerButton(ubuntuPeer).click();
   }
  });
  await check('closing an editor restores focus to its rebuilt service-card action',async()=>{
   const card=ui('services').querySelector('.card'),rule=card.dataset.ruleId;card.querySelector('.rule-controls>button').click();await flush();
   ui('manage-refresh').click();await flush();ui('editor-close').click();
   const rebuilt=[...ui('services').querySelectorAll('.card')].find(c=>c.dataset.ruleId===rule);
   assert.equal(document.activeElement,rebuilt.querySelector('.rule-controls>button'));
  });
  await check('a simulated successful save restores focus after busy and card reconstruction',async()=>{
   const card=ui('services').querySelector('.card'),rule=card.dataset.ruleId;card.querySelector('.rule-controls>button').click();await flush();
   ui('mapping-form').dispatchEvent(new window.Event('submit',{cancelable:true,bubbles:true}));await flush();
   allowApplyFixture=true;
   try{
    ui('mapping-apply').click();await flush();assert.equal(ui('mapping-editor').hidden,true);
    const rebuilt=[...ui('services').querySelectorAll('.card')].find(c=>c.dataset.ruleId===rule);
    assert.equal(document.activeElement,rebuilt.querySelector('.rule-controls>button'));assert.equal(document.activeElement.disabled,false);
    assert.match(ui('connection-message').textContent,/Fixture save complete/);
   }finally{allowApplyFixture=false;if(!ui('mapping-editor').hidden)ui('editor-close').click()}
  });
  await check('status refresh retains private login controls within the selected machine',async()=>{
   const chromium=navigation.services.find(s=>s.serviceId==='chromium-web'),priorLogin=chromium.login;
   chromium.login={username:'fixture-user',password:'fixture-password'};
   ui('manage-refresh').click();await flush();
   let card=document.querySelector('[data-service-id="chromium-web"]');
   card.querySelector('.service-extra').open=true;
   ui('manage-refresh').click();await flush();
   card=document.querySelector('[data-service-id="chromium-web"]');
   assertVisiblePeer(ubuntuPeer);
   assert.equal(card.querySelector('.service-extra').open,true);
   assert.equal(card.querySelectorAll('.login-help .login-row').length,2);
   assert.equal(card.querySelectorAll('.login-help button').length,2);
   const chromiumPassword=[...card.querySelectorAll('.login-row')].find(row=>row.querySelector('span').textContent==='密码').querySelector('code');
   assert.equal(chromiumPassword.textContent,chromium.login.password);
   if(priorLogin===undefined)delete chromium.login;else chromium.login=priorLogin;
   ui('manage-refresh').click();await flush();
  });
  await check('WeChat password stays masked while copy uses the stored value',async()=>{
   const base=navigation.services.find(service=>service.remote&&!isNodeService(service));
   const wechat={...base,id:'fixture-wechat-selkies',serviceId:'wechat-selkies',title:'微信远程桌面',name:'微信远程桌面',description:'',category:'应用',protocol:'https',url:'https://localhost:49001/',listen:'127.0.0.1:49001',target:'127.0.0.1:49001',remoteLabel:'远端 Ubuntu',peerName:'Ubuntu',peerPlatform:'linux',peerNodeId:ubuntuPeer,targetSource:null,authorizedDirectoryVerified:true,targetVerified:true,remoteConfigVerified:true,enabled:true,autoStart:false,remote:true,login:{username:'fixture-wechat-user',password:'fixture-wechat-password'}};
   let copied='';
   const priorClipboard=window.navigator.clipboard;
   const secureContext=Object.getOwnPropertyDescriptor(window,'isSecureContext');
   Object.defineProperty(window.navigator,'clipboard',{configurable:true,value:{writeText:async value=>{copied=value}}});
   Object.defineProperty(window,'isSecureContext',{configurable:true,value:true});
   navigation.services.push(wechat);
   try{
    peerButton(ubuntuPeer).click();ui('manage-refresh').click();await flush();
    const card=document.querySelector('[data-service-id="wechat-selkies"]');
    assert.ok(card);
    card.querySelector('.service-extra').open=true;
    const rows=[...card.querySelectorAll('.login-help .login-row')];
    const passwordRow=rows.find(row=>row.querySelector('span').textContent==='密码');
    assert.equal(rows.length,2);assert.ok(passwordRow);
    assert.equal(passwordRow.querySelector('code').textContent,'••••••••');
    assert.ok(!card.textContent.includes(wechat.login.password));
    passwordRow.querySelector('button').click();await flush();
    assert.equal(copied,wechat.login.password);
   }finally{
    navigation.services.splice(navigation.services.indexOf(wechat),1);
    if(priorClipboard===undefined)delete window.navigator.clipboard;else Object.defineProperty(window.navigator,'clipboard',{configurable:true,value:priorClipboard});
    if(secureContext===undefined)delete window.isSecureContext;else Object.defineProperty(window,'isSecureContext',secureContext);
    ui('manage-refresh').click();await flush();
   }
  });
  await check('theme changes preserve the selected machine, search, editor draft and monitoring',async()=>{
   peerButton(windowsPeer).click();filterButton('应用').click();
   ui('search').value='streamdesk-wsl';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));
   ui('manage-add').click();await flush();ui('mapping-name').value='Theme switching draft';enable();
   const before=stateReads;
   ui('theme-toggle').click();
   assert.equal(document.documentElement.dataset.theme,'dark');
   assert.equal(window.localStorage.getItem('veytrane-navigation-theme'),'dark');
   assert.equal(peerButton(windowsPeer).getAttribute('aria-selected'),'true');
   assert.equal(filterButton('应用').getAttribute('aria-pressed'),'true');
   assert.equal(ui('search').value,'streamdesk-wsl');assert.equal(visibleServices().length,3);
   assert.equal(ui('mapping-name').value,'Theme switching draft');
   assert.equal(ui('mapping-editor').hidden,false);
   assert.equal(ui('manage-monitor').checked,true);assert.equal(intervals.size,1);assert.equal(stateReads,before);
   ui('manage-refresh').click();await flush();
   assert.equal(document.documentElement.dataset.theme,'dark');
   ui('theme-toggle').click();assert.equal(document.documentElement.dataset.theme,'light');
   ui('manage-monitor').checked=false;ui('manage-monitor').dispatchEvent(new window.Event('change',{bubbles:true}));assertStopped();
   ui('editor-close').click();peerButton(ubuntuPeer).click();
  });
  await check('activity stays collapsed until requested',()=>{assert.equal(ui('manage-activity').hidden,true);assert.equal(ui('manage-activity-toggle').getAttribute('aria-expanded'),'false');ui('manage-activity-toggle').click();assert.equal(ui('manage-activity').hidden,false);ui('manage-activity-toggle').click();assert.equal(ui('manage-activity').hidden,true)});
  await check('diagnostic repeats are consolidated',()=>{assert.equal(ui('manage-diagnostics').textContent,'信令心跳已确认（32 次）')});
  await check('activity tabs expose only the selected view',()=>{ui('activity-diagnostics-tab').click();assert.equal(ui('activity-history-panel').hidden,true);assert.equal(ui('activity-diagnostics-panel').hidden,false);assert.equal(ui('activity-diagnostics-tab').getAttribute('aria-selected'),'true');ui('activity-history-tab').click()});
  await check('diagnostic capture uses the selected duration and reports start and stop',async()=>{
   if(ui('manage-activity').hidden)ui('manage-activity-toggle').click();
   ui('activity-logs-tab').click();await flush();
   assert.ok(logRequests>0);
   assert.match(ui('live-log-output').textContent,/Ubuntu/);
   assert.match(ui('live-log-output').textContent,/连接 #1234567897002/);
   assert.doesNotMatch(ui('live-log-output').textContent,new RegExp(String(peerKeys.get(peers[0]))));
   assert.match(ui('diagnostic-capture-status').textContent,/历史丢弃 2 条/);
   assert.equal(ui('diagnostic-seconds').value,'90');
   ui('diagnostic-seconds').value='300';
   const starts=captureCalls.filter(([kind])=>kind==='start').length;
   ui('diagnostic-start').click();ui('diagnostic-start').click();await flush();
   assert.equal(captureCalls.filter(([kind])=>kind==='start').length,starts+1);
   assert.deepEqual(captureCalls.at(-1),['start',{seconds:300}]);
   assert.match(ui('diagnostic-capture-status').textContent,/采集中/);
   assert.equal(ui('diagnostic-start').disabled,true);
   assert.equal(ui('diagnostic-stop').disabled,false);
   ui('diagnostic-stop').click();await flush();
   assert.deepEqual(captureCalls.at(-1),['stop',{}]);
   assert.match(ui('diagnostic-capture-status').textContent,/已结束.*diagnostics\/capture-fixture\.jsonl/);
   assert.match(ui('diagnostic-capture-status').textContent,/手动停止.*已写入 7 条.*采集丢弃 1 条/);
   assert.equal(ui('diagnostic-stop').disabled,true);
  });
  await check('history serially loads all pages and maps peer keys only in the local UI',async()=>{
   const before=historyCalls.length;
   ui('log-view-history').click();await flush();
   assert.deepEqual(historyCalls.slice(before),[{}, {before:5}]);
   assert.doesNotMatch(ui('diagnostic-capture-status').textContent,/历史丢弃/);
   assert.equal(ui('history-rows').querySelectorAll('tr').length,9);
   assert.match(ui('diagnostic-history-status').textContent,/已加载 9 条/);
   assert.match(ui('diagnostic-history-status').textContent,/历史不完整，已跳过 1 个损坏分段/);
   assert.match(ui('history-rows').textContent,/Ubuntu/);
   assert.match(ui('history-rows').textContent,/远端目标不可达/);
   assert.match(ui('history-rows').textContent,/IPv6 · 耗时 37 ms/);
   assert.match(ui('history-rows').textContent,/HTTP 探测.*HTTP 503/);
   assert.doesNotMatch(ui('history-rows').textContent,new RegExp(String(peerKeys.get(peers[0]))));
   for(const text of ['转发桥接','就绪','耗时 42 ms','RTT 1.3 ms','映射 #12','入站 是','系统错误 -1','原因 接入超时'])assert.match(ui('history-rows').textContent,new RegExp(text));
  });
  await check('history filters cover device, time, connection and anomalies across loaded pages',async()=>{
   const rows=()=>ui('history-rows').querySelectorAll('tr').length;
   ui('history-peer').value=String(peerKeys.get(peers[0]));ui('history-peer').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(rows(),5);
   ui('history-peer').value='';ui('history-peer').dispatchEvent(new window.Event('change',{bubbles:true}));
   ui('history-range').value='15m';ui('history-range').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(rows(),4);
   ui('history-range').value='all';ui('history-range').dispatchEvent(new window.Event('change',{bubbles:true}));
   ui('history-connection').value='705';ui('history-connection').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(rows(),1);
   ui('history-connection').value='';ui('history-connection').dispatchEvent(new window.Event('input',{bubbles:true}));
   ui('history-anomaly').checked=true;ui('history-anomaly').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(rows(),6);
   ui('history-peer').value=String(peerKeys.get(peers[0]));ui('history-peer').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(rows(),3);
  });
  await check('filtered history export contains only the diagnostic whitelist',async()=>{
   ui('history-anomaly').checked=false;ui('history-anomaly').dispatchEvent(new window.Event('change',{bubbles:true}));
   let exportedText='',download='';
   const create=window.URL.createObjectURL,revoke=window.URL.revokeObjectURL,anchorClick=window.HTMLAnchorElement.prototype.click,BlobClass=window.Blob;
   window.URL.createObjectURL=()=> 'blob:fixture';window.URL.revokeObjectURL=()=>{};
   window.Blob=function(parts,options){exportedText=parts.join('');return new BlobClass(parts,options)};window.Blob.prototype=BlobClass.prototype;
   window.HTMLAnchorElement.prototype.click=function(){download=this.download};
   try{ui('history-export').click();await flush()}finally{window.URL.createObjectURL=create;window.URL.revokeObjectURL=revoke;window.HTMLAnchorElement.prototype.click=anchorClick;window.Blob=BlobClass}
   assert.equal(download,'veytrane-diagnostic-history.json');
   const data=JSON.parse(exportedText),keys=['connectionId','generation','id','metrics','outcome','peer','stage','timestampMs'],metrics=new Set(['elapsedMs','route','count','osError','ipv4','ipv6','rttUs','mtu','lostPackets','sentPackets','rule','inbound','outbound','tls','relayConfigured','cause','family','httpStatus']);
   assert.deepEqual(data.find(entry=>entry.id===1).metrics,{httpStatus:503});
   assert.equal(data.find(entry=>entry.id===3).metrics.family,'ipv6');
   assert.equal(data.length,5);
   for(const entry of data){assert.deepEqual(Object.keys(entry).sort(),keys);for(const key of Object.keys(entry.metrics))assert.ok(metrics.has(key),key);assert.ok(entry.peer===null||Number.isSafeInteger(entry.peer))}
   assert.equal(data.find(entry=>entry.id===7).metrics.osError,-1);
   assert.equal(data.find(entry=>entry.id===9).metrics.rule,12);
   assert.doesNotMatch(JSON.stringify(data),/only-sensitive|Ubuntu|Windows/);
   assert.match(ui('diagnostic-history-status').textContent,/已导出 5 条/);
  });
  await check('history refresh and reopen replace stale data while hidden or blurred views stop loading',async()=>{
   historyPageOne[0].metrics.elapsedMs=77;
   let before=historyCalls.length;
   ui('history-refresh').click();await flush();
   assert.deepEqual(historyCalls.slice(before),[{}, {before:5}]);
   assert.match(ui('history-rows').textContent,/耗时 77 ms/);
   historyPageOne[0].metrics.elapsedMs=66;
   before=historyCalls.length;
   ui('log-view-live').click();ui('log-view-history').click();await flush();
   assert.deepEqual(historyCalls.slice(before),[{}, {before:5}]);
   assert.match(ui('history-rows').textContent,/耗时 66 ms/);
   const settled=historyCalls.length;
   hidden=true;document.dispatchEvent(new window.Event('visibilitychange'));ui('history-refresh').click();await flush();
   assert.equal(historyCalls.length,settled);
   hidden=false;focused=false;window.dispatchEvent(new window.Event('blur'));ui('history-refresh').click();await flush();
   assert.equal(historyCalls.length,settled);
   focused=true;window.dispatchEvent(new window.Event('focus'));assert.equal(historyCalls.length,settled);
   historyPageOne[0].metrics.elapsedMs=42;
   ui('activity-history-tab').click();
   if(!ui('manage-activity').hidden)ui('manage-activity-toggle').click();
  });
  await check('reconnect controls stay beside their own node',()=>{assert.equal(document.querySelectorAll('.node-signal [data-reconnect]').length,peers.length);for(const b of document.querySelectorAll('[data-reconnect]'))assert.ok(b.closest('.node-signal').querySelector('.node-info strong'))});
  await check('device phases display the complete connection progression',async()=>{
   const phases=[['pending','等待信令匹配'],['punching','打洞中'],['authenticating','建立连接中'],['negotiating','协商中'],['authorization_pending','认证中'],['connected','已连接'],['failed','连接失败'],['disconnected','未连接']];
   activeNodes=[...normalNodes,...phases.map(([phase],i)=>({id:(i+1).toString(16).padStart(32,'0'),label:'Phase '+phase,phase,rttMs:null,mappings:0}))];
   try{
    ui('manage-refresh').click();await flush();
    const rows=[...ui('manage-nodes').querySelectorAll('.node-signal')].filter(row=>row.querySelector('strong').textContent.startsWith('Phase '));
    assert.deepEqual(rows.map(row=>[row.querySelector('strong').textContent,row.querySelector('.node-state').textContent]),phases.map(([phase,text])=>['Phase '+phase,text]));
   }finally{activeNodes=normalNodes;ui('manage-refresh').click();await flush()}
  });
  await check('restart confirmation is secondary and cancel sends no request',()=>{ui('management-tools').open=true;ui('manage-restart').click();assert.equal(ui('management-tools').open,false);assert.equal(ui('manage-confirmation').hidden,false);assert.ok(ui('navigation-management').contains(ui('manage-confirmation')));assert.match(ui('manage-confirm-text').textContent,/全部/);ui('manage-confirm-cancel').click();assert.equal(ui('manage-confirmation').hidden,true)});
  await check('configuration draft survives a status refresh',async()=>{ui('manage-add').click();await flush();assert.equal(ui('mapping-editor').hidden,false);ui('mapping-name').value='Unsaved draft';ui('manage-refresh').click();await flush();assert.equal(ui('mapping-name').value,'Unsaved draft');assert.equal(ui('mapping-editor').hidden,false);ui('editor-close').click();assert.equal(ui('mapping-editor').hidden,true)});
  await check('existing service target is read-only until explicitly edited',async()=>{ui('manage-add').click();await flush();assert.equal(ui('mapping-target').readOnly,true);assert.equal(ui('mapping-name').value,'Preview service');ui('mapping-edit-target').click();assert.equal(ui('mapping-target').readOnly,false);ui('editor-close').click()});
  await check('new service has its own mode and a generated editable ID',async()=>{ui('manage-add').click();await flush();ui('mapping-mode-new').click();assert.equal(ui('mapping-mode-new').getAttribute('aria-pressed'),'true');assert.equal(ui('mapping-service-wrap').hidden,true);assert.equal(ui('mapping-new-wrap').hidden,false);assert.match(ui('mapping-new-id').value,/^service-[a-f0-9]{8}$/);assert.equal(ui('mapping-target').readOnly,false);assert.equal(ui('mapping-name').value,'');ui('editor-close').click()});
  await check('switching service modes preserves a new target draft',async()=>{ui('manage-add').click();await flush();ui('mapping-mode-new').click();const id=ui('mapping-new-id').value;ui('mapping-target').value='127.0.0.1:9876';ui('mapping-target').dispatchEvent(new window.Event('input',{bubbles:true}));ui('mapping-mode-existing').click();assert.equal(ui('mapping-target').value,'127.0.0.1:8080');ui('mapping-mode-new').click();assert.equal(ui('mapping-target').value,'127.0.0.1:9876');assert.equal(ui('mapping-new-id').value,id);ui('editor-close').click()});
  await check('local port and access method update the actual draft and route',async()=>{ui('manage-add').click();await flush();ui('mapping-port').value='23456';ui('mapping-port').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(ui('mapping-listen').value,'127.0.0.1:23456');assert.equal(ui('mapping-route-destination').textContent,'127.0.0.1:23456');ui('mapping-protocol').value='http';ui('mapping-protocol').dispatchEvent(new window.Event('change',{bubbles:true}));ui('mapping-path').value='/console';ui('mapping-path').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(ui('mapping-access-address').textContent,'http://127.0.0.1:23456/console');assert.equal(ui('mapping-path-wrap').hidden,false);ui('mapping-protocol').value='tcp';ui('mapping-protocol').dispatchEvent(new window.Event('change',{bubbles:true}));assert.equal(ui('mapping-access-address').textContent,'127.0.0.1:23456');assert.equal(ui('mapping-path-wrap').hidden,true);ui('editor-close').click()});
  await check('advanced loopback IPv6 remains intact when editing a port',async()=>{ui('manage-add').click();await flush();ui('mapping-bind-host').value='::1';ui('mapping-bind-host').dispatchEvent(new window.Event('input',{bubbles:true}));ui('mapping-port').value='23457';ui('mapping-port').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(ui('mapping-listen').value,'[::1]:23457');ui('editor-close').click()});
  await check('devices without remote configuration access cannot create services',async()=>{peerButton(windowsPeer).click();ui('manage-add').click();await flush();assert.equal(ui('mapping-peer').value,windowsPeer);assert.equal(ui('mapping-mode-new').disabled,true);assert.equal(ui('mapping-target-wrap').hidden,true);ui('mapping-mode-new').click();assert.equal(ui('mapping-service').value,'preview-service');ui('editor-close').click();peerButton(ubuntuPeer).click()});
  await check('new-service preview sends the unchanged Agent contract with the composed port',async()=>{ui('manage-add').click();await flush();ui('mapping-mode-new').click();ui('mapping-name').value='New preview service';ui('mapping-target').value='127.0.0.1:8088';ui('mapping-target').dispatchEvent(new window.Event('input',{bubbles:true}));ui('mapping-port').value='23600';ui('mapping-port').dispatchEvent(new window.Event('input',{bubbles:true}));ui('mapping-form').dispatchEvent(new window.Event('submit',{cancelable:true,bubbles:true}));await flush();assert.equal(lastPreview.listen,'127.0.0.1:23600');assert.equal(lastPreview.target,'127.0.0.1:8088');assert.equal(lastPreview.name,'New preview service');assert.match(lastPreview.serviceId,/^service-[a-f0-9]{8}$/);assert.equal(lastPreview.protocol,'tcp');assert.equal(lastPreview.enabled,true);assert.equal(ui('mapping-preview-box').hidden,false);ui('editor-close').click()});
  await check('search preserves runtime state and all mapping controls',()=>{ui('search').value='nginx-share';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(ui('services').querySelectorAll('.rule-controls').length,1);assert.equal(ui('services').querySelectorAll('.rule-controls button').length,4);assert.ok(ui('services').querySelector('.runtime-status'))});
  await check('clearing search restores controls on every mapping for the selected machine',()=>{ui('search').value='';ui('search').dispatchEvent(new window.Event('input',{bubbles:true}));assert.equal(ui('services').querySelectorAll('.rule-controls').length,navigation.services.filter(s=>s.remote&&!isNodeService(s)&&s.peerNodeId===ubuntuPeer).length);assert.equal(ui('node-services').querySelectorAll('.rule-controls').length,1)});
  await check('status refresh preserves an expanded service detail',async()=>{const card=ui('services').querySelector('.card');const rule=card.dataset.ruleId;card.querySelector('.service-extra').open=true;ui('manage-refresh').click();await flush();assert.equal([...ui('services').querySelectorAll('.card')].find(c=>c.dataset.ruleId===rule).querySelector('.service-extra').open,true)});
  await check('foreground monitoring reads status and remains enabled',async()=>{const tick=enable(),before=stateReads;tick();await flush();assert.equal(stateReads,before+1);assert.equal(ui('manage-monitor').checked,true)});
  await check('manual off clears the interval',()=>{ui('manage-monitor').checked=false;ui('manage-monitor').dispatchEvent(new window.Event('change',{bubbles:true}));assertStopped()});
  await check('visibility change clears polling and checkbox',()=>{enable();hidden=true;document.dispatchEvent(new window.Event('visibilitychange'));assertStopped();hidden=false});
  await check('window blur clears polling and checkbox',()=>{enable();window.dispatchEvent(new window.Event('blur'));assertStopped()});
  await check('page departure clears polling and checkbox',()=>{enable();window.dispatchEvent(new window.Event('pagehide'));assertStopped()});
  await check('hidden guard prevents requests even without a lifecycle event',async()=>{const tick=enable(),before=stateReads;hidden=true;tick();await flush();assertStopped();assert.equal(stateReads,before);hidden=false});
  await check('focus guard prevents requests even without a blur event',async()=>{const tick=enable(),before=stateReads;focused=false;tick();await flush();assertStopped();assert.equal(stateReads,before);focused=true});
  await hostScenario({
   name:'Windows host from bootstrap/state replaces every local Mac label without native-client copy',
   host:{platform:'windows',name:'Studio Windows',localAdminId:'local-admin',adminUrl:'http://127.0.0.1:7789/',tokenCommand:"Get-Content '.\\admin.token'"},
   bootstrapHost:{platform:'linux',name:'Bootstrap Linux',localAdminId:'bootstrap-admin'},
   hostSource:'host'
  });
  await hostScenario({
   name:'Linux host from navigation drives local names, peer grouping and editableTarget restrictions',
   host:{platform:'linux',name:'Linux Desk',localAdminId:'local-admin',adminUrl:'http://127.0.0.1:7789/'},
   hostSource:'navigation'
  });
  await hostScenario({
   name:'custom host from baseline keeps labels and admin identity fully data-driven',
   host:{platform:'linux',name:'Build Room',localAdminId:'operator-admin',adminUrl:'http://127.0.0.1:7790/'},
   hostSource:'baseline'
  });
  await check('file offline mode reads local identity from navigation-data.host',async()=>{
   const offlineHtml=html.replace('"platform": "macos"','"platform": "linux"').replace('"name": "Mac"','"name": "Offline Linux"');
   const offlineErrors=[],sink=new VirtualConsole();
   sink.on('jsdomError',error=>{if(error.type==='unhandled-exception'||/Uncaught/.test(error.message))offlineErrors.push(error)});
   let networkRequests=0;
   const isolated=new JSDOM(offlineHtml,{url:'file:///Volumes/1TB/Downloads/git/Veytrane/service-navigation.html',runScripts:'dangerously',pretendToBeVisual:true,virtualConsole:sink,beforeParse(w){
    w.matchMedia=query=>({matches:false,media:query,addEventListener(){},removeEventListener(){}});
    w.HTMLElement.prototype.scrollIntoView=function(){};
    w.fetch=async()=>{networkRequests++;throw new Error('offline mode must not fetch')};
   }});
   try{
    await flush();const d=isolated.window.document;
    assert.equal(offlineErrors.length,0,offlineErrors.map(error=>error.message).join('\n'));
    assert.match(d.getElementById('page-intro').textContent,/Offline Linux/);
    assert.match(d.getElementById('footer-route').textContent,/Offline Linux/);
    assert.match(d.getElementById('mapping-local-name').textContent,/Offline Linux/);
    assert.match(d.getElementById('manage-restart').textContent,/Offline Linux/);
    assert.match(d.getElementById('manage-nodes').textContent,/仅导航模式/);
    assert.equal(networkRequests,0);
   }finally{isolated.window.close()}
  });
  for(const failedRoute of ['bootstrap','state']){
   await check('initial '+failedRoute+' failure shows an honest recoverable connection state',async()=>{
    let failing=true,requests=0;
    const isolated=new JSDOM(html,{url:'http://127.0.0.1:3001/',runScripts:'dangerously',pretendToBeVisual:true,virtualConsole:consoleSink,beforeParse(w){
     w.matchMedia=query=>({matches:false,media:query,addEventListener(){},removeEventListener(){}});
     w.HTMLElement.prototype.scrollIntoView=function(){};
     w.fetch=async url=>{
      requests++;
      if(failing&&url==='/api/navigation/'+failedRoute)throw new TypeError('Failed to fetch');
      if(url==='/api/navigation/bootstrap')return {ok:true,json:async()=>({token:'test-session'})};
      assert.equal(url,'/api/navigation/state','recovery must never mutate the nodes');
      return {ok:true,json:async()=>({result:window.navigationSnapshot})};
     };
    }});
    try{
     await flush();const d=isolated.window.document,get=id=>d.getElementById(id);
     assert.doesNotMatch(get('manage-connection').textContent,/正在|已连接/);
     assert.match(get('manage-connection').textContent,/失败|不可用|未连接/);
     assert.doesNotMatch(get('manage-message').textContent,/Failed to fetch/);
     assert.doesNotMatch(get('manage-nodes').textContent,/正在读取|连接本机管理后端/);
     assert.match(get('manage-nodes').textContent,/未读取|不可用|失败/);
     assert.equal(get('manage-connect').hidden,false);assert.equal(get('manage-connect').disabled,false);
     assert.equal(get('manage-add').disabled,true);
     assert.ok(get('services').querySelectorAll('.card').length>0,'offline navigation remains usable');
     const previous=requests;failing=false;get('manage-connect').click();await flush();
     assert.ok(requests>previous);assert.equal(get('manage-connect').hidden,true);
     assert.equal(get('manage-add').disabled,false);
    }finally{isolated.window.close()}
   });
  }
  console.log(passed.length+' UI DOM checks passed; all APIs mocked, no live node requests issued');
 }finally{dom.window.close()}
})().catch(error=>{console.error(error);process.exitCode=1});
