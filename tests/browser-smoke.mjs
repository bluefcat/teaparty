// Optional browser regression test. Requires Playwright with Chromium installed.
import assert from 'node:assert/strict';
import { chromium } from 'playwright';
import { readFile } from 'node:fs/promises';

const assets = new URL('../image_library/web_assets/', import.meta.url);
const pageHtml = (await readFile(new URL('index.html', assets), 'utf8')).replace('%%MORI_TOKEN%%', 'fixture-token');
const rows = Array.from({length:45}, (_,i)=>({id:i+1,name:`photo-${i}.png`,path:`/tmp/managed_images/photo-${i}.png`,width:120,height:180+i*3,tags:['tag'],status:'ready',mtime:1,size:100,hash:String(i),duplicate:false,colors:[],error:''}));
const browser = await chromium.launch({headless:true,executablePath:process.env.CHROMIUM_PATH || undefined});
try {
    const page = await browser.newPage({viewport:{width:1360,height:800}});
    const errors=[];page.on('pageerror',error=>errors.push(error.message));
    await page.route('http://127.0.0.1:18479/**',async route=>{
        const path=new URL(route.request().url()).pathname;
        if(path==='/')return route.fulfill({contentType:'text/html',body:pageHtml});
        if(path==='/style.css'||path==='/app.js')return route.fulfill({contentType:path.endsWith('css')?'text/css':'application/javascript',body:await readFile(new URL(path.slice(1),assets))});
        if(path.startsWith('/api/media/'))return route.fulfill({contentType:'image/png',body:Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=','base64')});
        let json={ok:true};
        if(path==='/api/state')json={total:rows.length,settings:{},scan:{running:false,revision:rows.length,summary:'',completed:0,total:0,folder:'',device:'',status:''},events:[],errors:[]};
        if(path==='/api/search')json={total:rows.length,images:rows,tags:[['tag',rows.length]],resolved_tags:[],message:''};
        if(path==='/api/detail')json={image:rows[0],similar:rows.slice(1,8)};
        if(path==='/api/upload_image')rows.push({...rows[0],id:99,name:'upload.png'});
        return route.fulfill({json});
    });
    await page.goto('http://127.0.0.1:18479/');
    await page.locator('.pin').first().waitFor();
    assert.equal(await page.locator('.pin').count(),45);
    assert.equal(await page.locator('#folderSelect,[data-nav="folders"]').count(),0);
    await page.locator('#addFolder').click();assert(await page.locator('#folderModal').isVisible());
    await page.locator('[data-close="folder"]').first().click();
    await page.locator('[data-nav="colors"]').click();assert(await page.locator('#colorDrawer').evaluate(el=>el.classList.contains('open')));
    await page.locator('[data-close="color"]').first().click();
    await page.locator('.pin').first().click();await page.locator('#detailName').filter({hasText:'photo-0.png'}).waitFor();
    await page.goBack();await page.locator('.pin').first().waitFor();
    await page.locator('#imageFileInput').setInputFiles({name:'upload.png',mimeType:'image/png',buffer:Buffer.from('test')});
    await page.waitForFunction(()=>document.querySelector('#sideCount').textContent.trim()==='46');
    for(const width of [1366,1100,1050,900,800,600,390,320]){
        await page.setViewportSize({width,height:820});
        const view=await page.evaluate(()=>{
            document.querySelector('#sideCount').textContent='13,460';
            const r=s=>document.querySelector(s).getBoundingClientRect();
            return {overflow:document.documentElement.scrollWidth>innerWidth,brand:r('.brand strong').right,side:r('.sidebar').right,
                stat:r('.stat-number span').right,stats:r('.library-stats').right,setting:r('#sideSettings').height};
        });
        assert(!view.overflow,`overflow at ${width}`);
        if(width>800){assert(view.brand<=view.side+1);assert(view.stat<=view.stats+1);}
        else assert(view.setting>=44);
    }
    assert.deepEqual(errors,[]);
} finally {await browser.close();}
