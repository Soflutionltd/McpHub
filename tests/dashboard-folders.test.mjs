import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
const read = path => readFileSync(new URL('../'+path,import.meta.url),'utf8');
const vocabulary = read('crates/mcphub-core/src/discovery.txt');
const search = runInNewContext(read('static/discovery.js').replace('/*VOCABULARY*/',vocabulary)+'\ndiscovery;');
const folders = read('static/folders.js');

test('discovery has the same intent in both languages and NFC/NFD',()=>{
  const examples=[
    ['refonte interface','redesign an interface'],
    ['repenser une interface','rethink the interface'],
    ['piloter le navigateur','drive a web browser'],
    ['mettre en ligne un site','deploy a website'],
    ['faire une capture écran','take a screenshot'],
    ['lancer une requête SQL','run SQL query'],
    ['étude approfondie','in depth research'],
    ['recherche en profondeur','research in depth'],
    ['failles des dépendances','dependency vulnerabilities'],
    ['piloter le navigateur','control the browser'],
    ['déployer un site Cloudflare','deploy a Cloudflare website'],
    ['vérifier les traductions','check translations'],
    ['documentation OpenAI','OpenAI documentation'],
    ['recherche approfondie','deep research'],
    ['capture écran navigateur','browser screenshot'],
    ['exécuter une requête SQL','execute a SQL query'],
    ['lire un fichier GitHub','read a GitHub file'],
    ['audit des dépendances','dependency audit'],
    ['rechercher des écrans Mobbin','search Mobbin screens'],
    ['documentation bibliothèque Context7','Context7 library documentation'],
  ];
  for(const [fr,en] of examples){
    const concepts=phrase=>Array.from(search.terms(phrase)).sort();
    assert.deepEqual(concepts(fr),concepts(en),fr);
    assert.deepEqual(concepts(fr.normalize('NFD')),concepts(en),fr);
    assert.ok(concepts(fr).length);
  }
});

test('results use the name and description without changing the catalog',()=>{
  const catalog=[
    {name:'reports',summary:'Dependency analysis'},
    {name:'audit',summary:'User permissions'},
    {name:'library',summary:'Dependency audit'},
    {name:'i18n',summary:'Check language files'},
  ];
  const find=query=>search.rank(query,catalog,item=>item.name,item=>item.summary);
  assert.equal(find('audit des dépendances')[0],catalog[2]);
  assert.equal(find('audit')[0],catalog[1]);
  assert.equal(find('vérifier les traductions')[0],catalog[3]);
  assert.equal(find('inconnu').length,0);
  assert.deepEqual(catalog.map(item=>item.name),['reports','audit','library','i18n']);
});

test('each of the five sections goes back through the parent and then home',()=>{
  const scope={document:{getElementById:()=>({querySelectorAll:()=>[]})},catalogueLabels:{},
    labelForLocale:(_,en)=>en,currentView:'folders',switchView:view=>{scope.currentView=view}};
  const browser=runInNewContext(folders.replace('return {init,open,restore,','return {go,previous,init,open,restore,')+'\nfolderBrowser;',scope);
  for(const type of ['server','skill','rule','plugin','guardrail']){
    browser.go(type,'design');
    assert.equal(browser.path(),'folders/'+type+'/design');
    browser.previous();
    assert.equal(browser.path(),'folders/'+type);
    assert.equal(scope.currentView,'folders');
    browser.previous();
    assert.equal(scope.currentView,'overview');
  }
});

test('server guardrails reflect the actual server switch and local policy',()=>{
  const scope={document:{getElementById:()=>null},catalogueLabels:{},labelForLocale:(_,en)=>en,
    servers:[],catalogItems:[],guardrails:{servers:[
      {server:'demo',routes:[{effective:'auto'}],brought:[{mode:'ask'}],applies:true},
      {server:'other',routes:[],brought:[{mode:'ask'}],applies:false},
    ]}};
  const browser=runInNewContext(folders.replace('return {init,open,restore,','return {entries,state,init,open,restore,')+'\nfolderBrowser;',scope);
  assert.deepEqual(Array.from(browser.entries(),browser.state),['Auto','Ask','Not applied']);
});

test('the public skill directory only embeds metadata with safe repository paths',()=>{
  const sources=JSON.parse(read('static/skill-catalog.json'));
  assert.ok(sources.length>0);
  for(const source of sources){
    assert.deepEqual(Object.keys(source).sort(),['base','branch','repo','skills','stars','updated']);
    assert.match(source.repo,/^[\w.-]+\/[\w.-]+$/);
    assert.ok(Number.isInteger(source.stars)&&source.stars>=0);
    for(const value of [source.branch,...source.base.split('/'),...source.skills]){
      assert.match(value,/^[\w.-]+$/);
      assert.notEqual(value,'..');
    }
    assert.equal(source.skills.length,new Set(source.skills).size);
  }
});

test('early alerts render in both languages and escape tool names',()=>{
  const dashboard=read('static/dashboard.html');
  const extract=(name,next)=>dashboard.slice(dashboard.indexOf('function '+name+'('),dashboard.indexOf('function '+next+'('));
  for(const french of [true,false]){
    const context={
      labelForLocale:(fr,en)=>french?fr:en,
      count:String,esc:value=>value.replaceAll('<','&lt;').replaceAll('>','&gt;'),
    };
    const {contextMeasures,callWarnings}=runInNewContext(
      extract('contextMeasures','renderMeasures')+extract('callWarnings','renderFailures')+'\n({contextMeasures,callWarnings})',context);
    const monitor=[{expanded:false,n:4,medianUs:12,tokens:12,empty:4,alerts:['emptyStreak']}];
    const html=contextMeasures({monitor});
    assert.ok(html.includes(french?'4 recherches consécutives':'4 consecutive searches'));
    assert.equal(callWarnings([]),'');
    const transport=callWarnings([{server:'demo',tool:'<read>'}]);
    assert.ok(transport.includes(french?'3 erreurs d’appel':'3 consecutive call errors'));
    assert.ok(transport.includes('demo / &lt;read&gt;'));
    assert.ok(!transport.includes('<read>'));
  }
});
