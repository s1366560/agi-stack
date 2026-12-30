import { useI18n, type I18nKey } from '@/i18n/localeRuntime';

export function MarketConnection({issue, check}: {
  issue?: { key: I18nKey; detail?: string };
  check?: (host?: string) => void;
}) {
  const {t} = useI18n();
  if (!issue || !check || !['plugin.market.fakeIp','plugin.market.policy','plugin.market.dns'].includes(issue.key))
    return null;
  return <button type="button" className="btn ghost sm" onClick={() => check(issue.detail)}>
    {t('settings.find.market')}
  </button>;
}
