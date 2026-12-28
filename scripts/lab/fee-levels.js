// Regtest check of the fee levels (one will, several copies with a higher fee and a
// later date). Bitcoin Core runs in WSL, the pusher on Windows. Usage:
//   node fee-levels.js <bal-pusher.exe> <rpc port> <EMPTY work dir, deleted first> <a|b|c>
// a = one will from start to end, b = executor off, first level confirmed, heir removed,
// c = coins protected (tbl_value).
const {spawn}=require('child_process'),{DatabaseSync}=require('node:sqlite'),fs=require('fs');
const [,,exe,port,dir,part]=process.argv;fs.rmSync(dir,{recursive:true,force:true});fs.mkdirSync(dir,{recursive:true});
const DAY=86400,G=7,zmq=+port+1;let T=1900000000,wal='',node;
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function rpc(m,p=[],w=false){const r=await fetch(`http://127.0.0.1:${port}/${w?'wallet/w':''}`,{method:'POST',headers:{Authorization:'Basic '+Buffer.from('lab:lab').toString('base64')},body:JSON.stringify({method:m,params:p})});const j=await r.json();if(j.error)throw new Error(m+': '+j.error.message);return j.result}
async function start(first){const nd=`~/schei-fee-lab/we-${port}`;
 node=spawn('wsl',['-e','bash','-c',`${first?`rm -rf ${nd}; mkdir -p ${nd};`:''} exec ~/regtest-bal/dl/bitcoin-32.1/bin/bitcoind -regtest -datadir=${nd.replace('~','$HOME')} -rpcport=${port} -rpcuser=lab -rpcpassword=lab -listen=0 -server=1 -persistmempool=0 -txindex=1 -walletbroadcast=0 -fallbackfee=0.0001 -zmqpubhashblock=tcp://127.0.0.1:${zmq} -maxtipage=999999999 -mocktime=${T} -printtoconsole=0`],{stdio:'ignore'});
 for(let i=0;i<60;i++){try{await rpc('getblockcount');return}catch{await sleep(300)}}throw new Error('nodo non partito')}
let mine;
async function travel(ts){T=ts;await rpc('setmocktime',[ts]);for(let i=0;i<11;i++)await rpc('generateblock',[mine,[]]);}
const dbf=dir+'/bal.db';
function db(f){const d=new DatabaseSync(dbf);try{return f(d)}finally{d.close()}}
db(d=>d.exec("CREATE TABLE tbl_tx (txid PRIMARY KEY, date_creation TIMESTAMP DEFAULT CURRENT_TIMESTAMP, date_update TIMESTAMP DEFAULT CURRENT_TIMESTAMP, wtxid, ntxid, tx, locktime integer, network, network_fees, reqid, our_fees, our_address, status integer DEFAULT 0, push_err TEXT, confirmations INTEGER NOT NULL DEFAULT 0, retry_since INTEGER, retry_next INTEGER);CREATE TABLE tbl_inp(id, txid, in_txid, in_vout);CREATE TABLE tbl_out(id, txid, script_pubkey, amount, vout);CREATE TABLE tbl_stats (report_date TEXT, chain TEXT, totals INTEGER, waiting INTEGER, sent INTEGER, failed INTEGER, waiting_profit INTEGER, sent_profit INTEGER, missed_profit INTEGER, unique_inputs INTEGER);CREATE UNIQUE INDEX idx_stats_chain ON tbl_stats(chain);"));
async function push(){await new Promise((ok,ko)=>{const env={...process.env,RUST_LOG:'info',BAL_PUSHER_DB_FILE:dbf,BAL_PUSHER_REGTEST_HOST:'http://127.0.0.1',BAL_PUSHER_REGTEST_PORT:port,BAL_PUSHER_REGTEST_RPC_USER:'lab',BAL_PUSHER_REGTEST_RPC_PASSWORD:'lab',BAL_PUSHER_REGTEST_ZMQ_HASHBLOCK:`tcp://127.0.0.1:${zmq}`};
 const p=spawn(exe,['regtest'],{env,cwd:dir});let o='';const to=setTimeout(()=>{p.kill();ko(new Error('pusher: '+o.slice(-600)))},15000);
 p.stderr.on('data',b=>{o+=b;if(o.includes('waiting new blocks')){clearTimeout(to);fs.appendFileSync(dir+'/pusher.log',o);p.on('exit',ok);p.kill()}})})}
async function coin(){const a=await rpc('getnewaddress',[],true);const id=await rpc('sendtoaddress',[a,1],true);await rpc('sendrawtransaction',[(await rpc('gettransaction',[id],true)).hex]);const h=(await rpc('generatetoaddress',[1,mine]))[0];const t=await rpc('getrawtransaction',[id,true,h]);return{txid:id,vout:t.vout.findIndex(v=>v.scriptPubKey.address===a)}}
let addr=[];
async function will(c,rate,lock,nh=3){const mk=async fee=>{const outs=addr.slice(0,nh).map((a,i)=>({[a]:((1e8-fee)/nh|0)/1e8}));const raw=await rpc('createrawtransaction',[[{...c,sequence:0xfffffffd}],outs,lock]);return rpc('signrawtransactionwithwallet',[raw],true)};
 const v=(await rpc('decoderawtransaction',[(await mk(1000)).hex])).vsize;const s=await mk(v*rate);const d=await rpc('decoderawtransaction',[s.hex]);
 db(x=>x.prepare("INSERT INTO tbl_tx(txid,tx,locktime,network,our_fees,status) VALUES(?,?,?,'regtest','1000',0)").run(d.txid,s.hex,lock));return d.txid}
const pool=async t=>(await rpc('getrawmempool')).includes(t);
const row=t=>db(d=>d.prepare('SELECT * FROM tbl_tx WHERE txid=?').get(t));
const stats=()=>db(d=>d.prepare('SELECT totals,waiting,sent,failed FROM tbl_stats').get());
const val=()=>db(d=>{const v=d.prepare('SELECT protected_sats p,active_plans a,expected_fees f FROM tbl_value').get();return v?[v.p,v.a,v.f].join(' '):'niente'});
const age=(t,days)=>db(d=>d.prepare("UPDATE tbl_tx SET date_creation=datetime('now',?) WHERE txid=?").run('-'+days+' days',t));
let bad=0;const check=(n,ok,x='')=>{if(!ok)bad++;console.log(ok?'OK  ':'NO  ',n,ok?'':x)};
(async()=>{try{await start(true);await rpc('setmocktime',[T]);await rpc('createwallet',['w']);mine=await rpc('getnewaddress',[],true);await rpc('generatetoaddress',[110,mine]);
 for(let i=0;i<4;i++)addr.push(await rpc('getnewaddress',['','bech32'],true));
 let D,c,lo,hi;if(part==='c'){const V=(n,w)=>{const g=val();check(n,g===w,g+' invece di '+w)};D=T+50*DAY;c=await coin();
 for(let i=0;i<3;i++){for(const [r,g] of [[10,0],[100,G]])age(await will(c,r,D-i*DAY+g*DAY),30-i*10)}await push();V('6 buste, 3 versioni a due fee: 1 BTC, 1 piano, 1 fee','100000000 1 1000');
 await rpc('lockunspent',[false,[c]],true);const c2=await coin();await rpc('lockunspent',[false,[c2]],true);const o=await will(c2,10,D+90*DAY);await push();V('altro portafoglio: si somma','200000000 2 2000');
 // a plan with two deliveries: the second spends the change of the first
 const p1=await rpc('decoderawtransaction',[row(o).tx]);const pv=[{txid:o,vout:0,scriptPubKey:p1.vout[0].scriptPubKey.hex,amount:p1.vout[0].value}];
 const ch=await rpc('signrawtransactionwithwallet',[await rpc('createrawtransaction',[[{txid:o,vout:0,sequence:0xfffffffd}],[{[addr[3]]:0.3}],D+400*DAY]),pv],true);const cid=(await rpc('decoderawtransaction',[ch.hex])).txid;
 db(x=>x.prepare("INSERT INTO tbl_tx(txid,tx,locktime,network,our_fees,status) VALUES(?,?,?,'regtest','1000',0)").run(cid,ch.hex,D+400*DAY));await push();V('seconda consegna dello stesso piano: stessi BTC, una fee in piu','200000000 2 3000');
 const sp=await rpc('signrawtransactionwithwallet',[await rpc('createrawtransaction',[[c],[{[mine]:0.999}]])],true);await rpc('sendrawtransaction',[sp.hex]);await push();V('il proprietario spende: quel piano esce subito','100000000 1 2000');
 await rpc('generatetoaddress',[1,mine]);await push();V('  e resta fuori dopo la conferma','100000000 1 2000');
 await travel(D+90*DAY+3700);await push();check('prima consegna spedita',await pool(o));await rpc('generatetoaddress',[1,mine]);await push();
 const left=Math.round(p1.vout[0].value*1e8);V('prima consegna confermata: resta la parte della seconda',left+' 1 1000');
 }if(part==="c")return;if(part!=="b"){D=T+5*DAY;c=await coin();lo=await will(c,10,D);hi=await will(c,100,D+G*DAY);
 await push();check('prima della data non parte niente',!await pool(lo)&&!await pool(hi));
 check('conta 1 eredita, non 2',stats().totals===1&&stats().waiting===1,JSON.stringify(stats()));
 await travel(D+3700);await push();check('alla consegna parte la 10',await pool(lo)&&!await pool(hi));
 await travel(D+(G-1)*DAY);await push();check('dopo 6 giorni c\'e ancora la 10',await pool(lo));
 await travel(D+G*DAY+7300);await push();check('dopo 7 giorni la 100 sostituisce la 10',await pool(hi)&&!await pool(lo));
 let r=row(lo);check('la 10 e segnata come sostituita',(r.push_err||'').startsWith('replaced:')&&r.retry_next==null,JSON.stringify([r.status,r.push_err,r.retry_next]));
 const n=()=>(fs.readFileSync(dir+'/pusher.log','utf8').match(new RegExp('to be pushed: '+lo,'g'))||[]).length;let k=n();
 await rpc('generateblock',[mine,[]]);await push();await rpc('generateblock',[mine,[]]);await push();check('la 10 non viene piu rimandata',n()===k,`${n()-k} invii`);
 check('ancora 1 eredita, spedita',stats().totals===1&&stats().sent===1&&stats().waiting===0,JSON.stringify(stats()));
 await rpc('stop');await sleep(2500);await start(false);await rpc('setmocktime',[T+10]);await rpc('loadwallet',['w']).catch(()=>{});
 check('nodo riavviato: mempool vuota',(await rpc('getrawmempool')).length===0);
 await push();await rpc('generateblock',[mine,[]]);await push();check('la 100 torna in rete da sola',await pool(hi)&&!await pool(lo));
 await rpc('generatetoaddress',[1,mine]);await push();check('confermata: la 10 resta ferma',row(hi).confirmations===1&&row(lo).status===0,JSON.stringify([row(hi).confirmations,row(lo).status]));
 await rpc('generatetoaddress',[6,mine]);await push();await push();check('dopo 6 conferme la 10 e chiusa',row(lo).status===2&&(row(lo).push_err||'').startsWith('replaced:'),row(lo).push_err);
 check('conta 1 spedita, 0 perse',stats().sent===1&&stats().failed===0,JSON.stringify(stats()));
 }if(part==="a")return;
 // 2: executor spento 40 giorni
 D=T+DAY;c=await coin();lo=await will(c,10,D);hi=await will(c,100,D+G*DAY);await travel(D+40*DAY);await push();
 check('spento 40 giorni: riparte dalla 10',await pool(lo)&&!await pool(hi));
 await travel(T+(G-1)*DAY);await push();check('  6 giorni dopo ancora la 10',await pool(lo));
 await travel(T+DAY+3700);await push();check('  7 giorni dopo parte la 100',await pool(hi));await rpc('generatetoaddress',[1,mine]);await push();
 // 3: la 10 passa subito
 D=T+DAY;c=await coin();lo=await will(c,10,D);hi=await will(c,100,D+G*DAY);await travel(D+3700);await push();await rpc('generatetoaddress',[7,mine]);await push();
 await travel(D+(G+1)*DAY);await push();await push();check('la 10 confermata: la 100 non serve e si chiude',row(lo).confirmations>6&&row(hi).status===2,JSON.stringify([row(lo).confirmations,row(hi).status,row(hi).push_err]));
 // 4: erede tolto, vecchie buste ancora qui
 D=T+5*DAY;c=await coin();const o1=await will(c,10,D,4),o2=await will(c,100,D+G*DAY,4),n1=await will(c,11,D-DAY,3),n2=await will(c,101,D+(G-1)*DAY,3);
 await travel(D-DAY+3700);await push();check('erede tolto: parte la nuova 11',await pool(n1));
 await travel(D+3700);await push();check('  la vecchia 10 non la sostituisce',await pool(n1)&&!await pool(o1));
 await travel(D+(G-1)*DAY+7300);await push();check('  la nuova 101 sostituisce la 11',await pool(n2)&&!await pool(n1));
 await travel(D+G*DAY+11000);await push();check('  la vecchia 100 non la sostituisce',await pool(n2)&&!await pool(o2));
 await rpc('generatetoaddress',[1,mine]);
 // 5: busta unica
 D=T+DAY;c=await coin();lo=await will(c,50,D);await travel(D+3700);await push();check('busta unica da 50: come prima',await pool(lo));
}catch(e){bad++;console.log('ERRORE',e.message)}finally{try{await rpc('stop')}catch{};console.log(bad?bad+' problemi':'tutto bene');setTimeout(()=>process.exit(0),1500)}})();
