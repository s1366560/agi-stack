import type { BrowserWindow, MenuItemConstructorOptions } from 'electron';

const commands = ['workspace-open','workspace-add','new-session','command-palette','open-settings',
  'update-check','update-download','update-restart','update-release'];
const updateLabels = {
  'update-check':['Check for Updates…','检查更新…'],
  'update-download':['Download Update','下载更新'],
  'update-restart':['Restart to Update…','重启并更新…'],
  'update-release':['Open Release Page','打开发行页面'],
};

export function applicationMenu(
  install:(items:MenuItemConstructorOptions[])=>void,
  current:()=>BrowserWindow|null,
  pick:(title:string)=>Promise<string[]>,
  onReload?:()=>void,
) {
  let zh=false;
  let available=new Set<string>();
  let revision=0;

  function build() {
    const index=zh?1:0;
    const mac=process.platform==='darwin';
    const issued=revision;
    const target=(id:string)=>{
      const window=current();
      return window && !window.isDestroyed() && available.has(id) && issued===revision ? window.webContents : null;
    };
    const item=(id:string,labels:string[],accelerator?:string):MenuItemConstructorOptions=>({
      id,label:labels[index],accelerator,enabled:available.has(id),
      click:()=>{
        const contents=target(id);
        if (!contents) return;
        if (id==='workspace-open'||id==='workspace-add') {
          const open=id==='workspace-open';
          void pick(labels[index]).then(paths=>{
            if (paths.length && target(id)===contents) {
              contents.send(open?'desktop:workspace-picked':'desktop:folders-added',paths);
            }
          }).catch(()=>{});
        } else contents.send('desktop:menu-command',id);
      },
    });
    const update=Object.keys(updateLabels).find(id=>available.has(id)) as keyof typeof updateLabels|undefined;
    install([
      ...(mac ? [{role:'appMenu' as const}] : []),
      {label:zh?'文件':'File',submenu:[
        item('workspace-open',['Open Workspace…','打开工作区…'],'CmdOrCtrl+O'),
        item('workspace-add',['Add Folder to Workspace…','向工作区添加文件夹…'],'CmdOrCtrl+Shift+O'),
        item('new-session',['New Session','新建会话'],'CmdOrCtrl+N'),
        item('command-palette',['Command Palette','命令面板'],'CmdOrCtrl+K'),
        item('open-settings',['Settings…','设置…'],'CmdOrCtrl+,'),
        ...(update ? [item(update,updateLabels[update])] : []),
        {type:'separator'},mac?{role:'close'}:{role:'quit'},
      ]},
      {role:'editMenu'},
      {
        id:'view-menu',
        label:zh?'视图':'View',
        submenu:[
          {
            id:'view-reload',
            label:zh?'重新加载':'Reload',
            accelerator:'CmdOrCtrl+R',
            click:()=>{
              if (onReload) { onReload(); return; }
              const win=current();
              if (win && !win.isDestroyed()) win.webContents.reload();
            },
          },
          {role:'forceReload'},
          {role:'toggleDevTools'},
          {type:'separator'},
          {role:'resetZoom'},
          {role:'zoomIn'},
          {role:'zoomOut'},
          {type:'separator'},
          {role:'togglefullscreen'},
        ],
      },
      {role:'windowMenu'},
    ]);
  }
  return {
    chinese:()=>zh,
    locale(value:string) {zh=value.toLowerCase().startsWith('zh');build();},
    update(raw:unknown) {
      if (!Array.isArray(raw) || raw.length>commands.length || raw.some(id=>!commands.includes(id))) return false;
      const next=new Set<string>(raw);
      if (next.size===available.size && [...next].every(id=>available.has(id))) return true;
      available=next;
      revision++;
      build();
      return true;
    },
    reset() {available.clear();revision++;build();},
  };
}
