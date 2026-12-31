import type { I18nKey } from '@/i18n/localeRuntime';
import type { Access } from './catalog';

type Translate = (key: I18nKey) => string;
type Category = 'general'|'network'|'security'|'inspector';
type Item = { category: Category; field:string; title:I18nKey; aliases:string; permitted?:keyof Access };

// Only host-owned, stable fields are routable. Search never inspects a user's entries.
const items: Item[] = [
  {category:'general',field:'language',title:'settings.language.label',aliases:'language locale 语言'},
  {category:'general',field:'theme',title:'settings.appearance.label',aliases:'appearance theme dark light 外观 主题 亮色 暗色'},
  {category:'general',field:'developerMode',title:'settings.developerMode.label',aliases:'developer mode inspector diagnostics debug 开发者模式 诊断 检查器 调试'},
  {category:'network',field:'general',title:'settings.network.test.group',aliases:'test url policy tester 网址测试 策略测试'},
  {category:'network',field:'market',title:'settings.find.market',aliases:'marketplace plugin market connection 插件市场连接 市场连接'},
  {category:'network',field:'web_fetch',title:'settings.find.web',aliases:'web_fetch web fetch 网页抓取 网络抓取'},
  {category:'network',field:'mcp',title:'settings.find.mcp',aliases:'mcp connection mcp 连接 mcp连接'},
  {category:'security',field:'tenants',title:'settings.find.tenants',aliases:'tenants members roles 租户 角色 成员',permitted:'can_admin_tenants'},
  {category:'security',field:'users',title:'settings.find.users',aliases:'users accounts 用户 账号',permitted:'can_manage_users'},
  {category:'security',field:'keys',title:'settings.find.keys',aliases:'api keys api 密钥 api密钥 访问密钥',permitted:'can_admin_tenants'},
  {category:'security',field:'permissions',title:'settings.find.permissions',aliases:'rbac permission catalog 权限目录'},
  {category:'security',field:'audit',title:'settings.find.audit',aliases:'security audit 安全审计',permitted:'can_inspect_events'},
  {category:'inspector',field:'routes',title:'settings.find.routes',aliases:'routes 路由',permitted:'can_inspect_routes'},
  {category:'inspector',field:'catalog',title:'settings.find.events',aliases:'events 事件目录',permitted:'can_inspect_events'},
  {category:'inspector',field:'log',title:'settings.find.log',aliases:'event log 事件日志',permitted:'can_inspect_events'},
];

export function hostMatches(term:string, access: Access, t:Translate) {
  return !term ? [] : items.filter(item=>(!item.permitted || access[item.permitted]) &&
    (t(item.title)+' '+item.aliases).toLowerCase().includes(term));
}

export function scopeLabel(scope:string, t:Translate) {
  switch(scope){
    case 'profile': return t('settings.forProfile');
    case 'tenant': return t('settings.forTenant');
    case 'user': case 'personal': return t('settings.forUser');
    case 'session': return t('settings.scope.session');
    case 'project': return t('settings.scope.project');
    case 'global': case 'host': return t('settings.scope.global');
    default: return scope;
  }
}
