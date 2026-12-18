// The landing page's content. It holds the hero, how it works, the decoded signature, bots, the
// trust model and the final call to action, under the shared frame's header row.
// It takes what it needs as props (the network and the footer) and reads nothing from the app's
// services. LandingPage.tsx gives it the configured network and the app's footer.
// The motion is in use-reveal.ts and the look in landing.css. Dark and light follow the app's
// theme, `data-theme` on <html>. There is no inline script or HTML string, so CSP and Trusted
// Types hold as everywhere else in the app.
import type { ComponentChildren } from 'preact';
import { useEffect, useRef } from 'preact/hooks';
import { appTitle, useDocumentTitle } from '../../app/page-title';
import { t } from '../../i18n';
import { Brand, GitHubIcon, Logo, SiteHeader, SkipLink, ThemeToggle } from '../shell/frame-parts';
import { NetworkChip } from '../shell/NetworkBadge';
import { TIGHT_QUERY, useMedia } from '../shell/narrow';
import type { NetworkName } from '../../config';
import { APP_HASH, feedbackActions, landingNetworkText, REPO_URL, siteName } from './landing-model';
import { useHeroGo, useReveal } from './use-reveal';
import './landing.css';

function ArrowIcon() {
  return (
    <svg class="lp-ico" viewBox="0 0 20 20" aria-hidden="true" focusable="false">
      <path d="M4 10h11m-4-4.5L15.5 10 11 14.5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" />
    </svg>
  );
}

/** Scrolls back to the top. The brand uses it because a hash link would be a route here. */
export function toTop(e: Event) {
  e.preventDefault();
  const smooth = !(typeof matchMedia === 'function' && matchMedia('(prefers-reduced-motion: reduce)').matches);
  window.scrollTo({ top: 0, behavior: smooth ? 'smooth' : 'auto' });
}

/** One line of a big heading. It rises out of its own clip, and `d` is its delay step. */
function Ln(props: { d?: 1 | 2 | 3; class?: string; children: ComponentChildren; hidden?: boolean }) {
  const cls = ['lp-ln', props.d ? `lp-d${props.d}` : '', props.class ?? ''].filter(Boolean).join(' ');
  return (
    <span class={cls} aria-hidden={props.hidden ? 'true' : undefined}>
      <span>{props.children}</span>
    </span>
  );
}

/** The calls to action. `appLinks` false (a landing-only host) leaves out "Open the app". */
function Ctas(props: { class?: string; appLinks: boolean }) {
  return (
    <div class={`lp-ctas${props.class ? ` ${props.class}` : ''}`}>
      {props.appLinks ? (
        <a class="lp-pill lp-pill-solid" href={APP_HASH} data-testid="landing-cta">
          <span class="btn-label">{t('landing.openApp')}</span> <ArrowIcon />
        </a>
      ) : null}
      <a class="lp-pill lp-pill-line" href={REPO_URL}>
        <GitHubIcon class="lp-ico" />
        <span class="btn-label">{t('landing.github')}</span>
      </a>
    </div>
  );
}

/**
 * The landing page's header, which is the shared frame's row with the app's height, column, brand
 * and controls. It adds GitHub, the network chip, "Open the app" and the theme toggle, which is
 * the app's one stored preference. A phone keeps the brand, the chip, "Open the app" and the
 * toggle, since GitHub is in the hero and the footer. A landing-only host (`appLinks` false) has no
 * "Open the app".
 */
function Nav(props: { network: string; appLinks: boolean }) {
  const tight = useMedia(TIGHT_QUERY);
  return (
    <SiteHeader context="landing" testid="landing-nav" brand={<Brand testid="landing-brand" onClick={toTop} label={t('landing.toTop')} />}>
      <nav class="header-tools" aria-label={t('landing.nav.label')}>
        <a class="btn btn-ghost btn-sm fh-wide" href={REPO_URL}>
          <GitHubIcon />
          <span class="btn-label">{t('landing.github')}</span>
        </a>
        <NetworkChip network={props.network} short={tight} />
        {props.appLinks ? (
          <a class="btn btn-sm btn-pill" href={APP_HASH} data-testid="landing-open-app">
            <span class="btn-label">{t('landing.openApp')}</span>
          </a>
        ) : null}
        <ThemeToggle />
      </nav>
    </SiteHeader>
  );
}

function Step(props: { n: string; title: string; children: ComponentChildren }) {
  return (
    <div class="lp-st lp-rv">
      <span class="lp-n">{props.n}</span>
      <h3>{props.title}</h3>
      <p>{props.children}</p>
    </div>
  );
}

function Row(props: { k: string; v: string; vClass: string; children: ComponentChildren }) {
  return (
    <div class="lp-lr lp-rv">
      <span class="lp-k">{props.k}</span>
      <p>{props.children}</p>
      <span class={`lp-v ${props.vClass}`}>{props.v}</span>
    </div>
  );
}

/**
 * Keeps the closing heading on its two lines ("The book" / "is open."), whatever font the
 * viewer's system gives it. The page brings no font of its own, and a wider fallback than Inter
 * Display would break each line in two. Each line is unwrapped (landing.css). Where the widest
 * one does not fit beside the mark, the heading's type shrinks until it does.
 */
function useFitLines(head: { current: HTMLDivElement | null }) {
  useEffect(() => {
    const el = head.current;
    const h2 = el?.querySelector('h2');
    if (!el || !h2) return;
    let seen = '';
    const fit = (force: boolean) => {
      // The mark beside the heading is sized by the window (vw) and the row stops growing at its
      // maximum, so the window's width counts too.
      const key = `${el.clientWidth}/${window.innerWidth}`;
      if (!force && key === seen) return;
      seen = key;
      h2.style.removeProperty('font-size');
      const room = h2.clientWidth;
      const need = Math.max(0, ...Array.from(h2.querySelectorAll<HTMLElement>('.lp-ln > span'), (s) => s.scrollWidth));
      if (room > 0 && need > room) h2.style.fontSize = `${Math.floor((parseFloat(getComputedStyle(h2).fontSize) * room) / need)}px`;
    };
    fit(true);
    const ro = typeof ResizeObserver === 'function' ? new ResizeObserver(() => fit(false)) : null;
    ro?.observe(el);
    const onResize = () => fit(false);
    window.addEventListener('resize', onResize);
    void document.fonts?.ready.then(() => fit(true));
    return () => {
      ro?.disconnect();
      window.removeEventListener('resize', onResize);
    };
  }, []);
}

/** The bots section's terminal for `network`. It shows commands only, as a dry run. */
function botExample(network: string): string {
  return [
    `$ kob book TUSD --network ${network} --json`,
    '$ kob place limit --token TUSD --side buy \\',
    '    --amount 100TUSD --price 0.24KAS \\',
    `    --network ${network} --key-file maker.key \\`,
    '    --dry-run --json',
    '$ kob watch fills --token TUSD --json',
    '# one JSON event per line (NDJSON)',
  ].join('\n');
}

/**
 * The page. `network` is the deployment's network from the app's config. `footer` is the page's
 * footer, which LandingPage.tsx takes from the app. `appLinks` false (a landing-only host, config
 * `landingOnly`) leaves out every link into the app; the page is otherwise the same.
 */
export function LandingContent(props: { network: string; footer: ComponentChildren; appLinks?: boolean }) {
  const { network } = props;
  const appLinks = props.appLinks ?? true;
  useDocumentTitle(appTitle());
  const root = useRef<HTMLDivElement>(null);
  useReveal(root);
  const go = useHeroGo();
  const finalHead = useRef<HTMLDivElement>(null);
  useFitLines(finalHead);
  const site = siteName(typeof location === 'undefined' ? '' : location.hostname);
  const net = landingNetworkText(network as NetworkName, site);

  // The page has its own background behind overscroll, while the body is the app's. It opens at
  // its top, and so does the app page a link leads to. A hash change keeps the scroll position
  // and this page is much taller than the app's.
  useEffect(() => {
    document.body.classList.add('lp-body');
    window.scrollTo(0, 0);
    return () => {
      document.body.classList.remove('lp-body');
      window.scrollTo(0, 0);
    };
  }, []);

  return (
    <>
      <SkipLink />
      <Nav network={network} appLinks={appLinks} />
      <div class="lp" ref={root} data-testid="landing" data-network={network}>
        <main class="lp-main" id="main" tabIndex={-1} data-testid="main" data-route="#/">
          <section class={`lp-hero${go ? ' lp-go' : ''}`} data-testid="landing-hero">
            <div class="lp-wrap">
              <p class="lp-kicker lp-fade">
                {t('landing.kicker')}{' '}
                <span class="lp-chip lp-hero-chip" title={net.chipTip} data-testid="landing-chip">
                  <span class="chip-label">{net.chip}</span>
                </span>
              </p>
              <h1 aria-label={t('landing.h1')} data-testid="landing-h1">
                <Ln hidden>{t('landing.h1.l1')}</Ln>
                <Ln hidden d={1}>
                  {t('landing.h1.l2')}
                </Ln>
                <Ln hidden d={2} class="lp-accent">
                  {t('landing.h1.l3')}
                </Ln>
              </h1>
              <p class="lp-tagline lp-fade">{t('landing.tagline')}</p>
              <div class="lp-hero-foot lp-fade">
                <p>
                  <b>{t('landing.hero.lead')}</b> {t('landing.hero.body')}
                </p>
                <Ctas appLinks={appLinks} />
              </div>
            </div>
          </section>

          <section class="lp-bleed" aria-label={t('landing.bleed.label')}>
            <div class="lp-bigbook" aria-hidden="true" data-testid="landing-bigbook">
              {[0, 1, 2, 3, 4, 5, 6, 7].map((i) => (
                <i key={i} class="lp-bb" />
              ))}
            </div>
            <div class="lp-bleed-cap">
              <div class="lp-wrap">
                <div class="lp-rv">
                  <h2>{t('landing.bleed.title')}</h2>
                  <p data-testid="landing-bleed-body">
                    <span class="lp-line">{t('landing.bleed.body.l1')}</span> <span class="lp-line">{t('landing.bleed.body.l2')}</span>
                  </p>
                </div>
              </div>
            </div>
          </section>

          <section class="lp-sec lp-sec-how">
            <div class="lp-wrap">
              <div class="lp-label lp-rv">{t('landing.how.label')}</div>
              <h2 class="lp-big">
                <Ln>{t('landing.how.l1')}</Ln>
                <Ln d={1} class="lp-dim">
                  {t('landing.how.l2')}
                </Ln>
              </h2>
              <p class="lp-intro lp-rv">{t('landing.how.intro')}</p>
              <div class="lp-steps">
                <Step n="01" title={t('landing.how.s1.title')}>
                  {t('landing.how.s1.body')}
                </Step>
                <Step n="02" title={t('landing.how.s2.title')}>
                  {t('landing.how.s2.body')}
                </Step>
                <Step n="03" title={t('landing.how.s3.title')}>
                  {t('landing.how.s3.body')} <a href={REPO_URL}>{t('landing.how.s3.link')}</a>
                </Step>
                <Step n="04" title={t('landing.how.s4.title')}>
                  {t('landing.how.s4.body')}
                </Step>
              </div>
            </div>
          </section>

          <section class="lp-sec lp-sec-flush">
            <div class="lp-wrap lp-decode">
              <div>
                <div class="lp-label lp-rv">{t('landing.sign.label')}</div>
                <h2 class="lp-big">
                  <Ln>{t('landing.sign.l1')}</Ln>
                  <Ln d={1}>{t('landing.sign.l2')}</Ln>
                </h2>
                <p class="lp-intro lp-rv">{t('landing.sign.intro')}</p>
              </div>
              <div class="lp-rv lp-d1">
                <div class="lp-tx" role="img" aria-label={t('landing.tx.aria')}>
                  <div class="lp-tx-h">
                    <span>{t('landing.tx.head')}</span>
                    <b>{t('landing.tx.decoded')}</b>
                  </div>
                  <div class="lp-tx-sec">{t('landing.tx.place')}</div>
                  <dl>
                    <dt>{t('landing.tx.token')}</dt>
                    <dd class="lp-s">{t('landing.tx.token.v')}</dd>
                    <dt>{t('landing.tx.kas')}</dt>
                    <dd class="lp-s">{t('landing.tx.kas.v')}</dd>
                    <dt>{t('landing.tx.locked')}</dt>
                    <dd>{t('landing.tx.locked.v')}</dd>
                    <dt>{t('landing.tx.fee')}</dt>
                    <dd>{t('landing.tx.fee.v')}</dd>
                  </dl>
                  <div class="lp-tx-sec">{t('landing.tx.order')}</div>
                  <dl>
                    <dt>{t('landing.tx.amount')}</dt>
                    <dd>{t('landing.tx.amount.v')}</dd>
                    <dt>{t('landing.tx.limit')}</dt>
                    <dd>{t('landing.tx.limit.v')}</dd>
                    <dt>{t('landing.tx.expires')}</dt>
                    <dd>{t('landing.tx.expires.v')}</dd>
                  </dl>
                  <div class="lp-ok">
                    <i />
                    {t('landing.tx.ok')}
                  </div>
                </div>
                <p class="lp-tx-note" data-testid="landing-tx-note">
                  {net.txNote}
                </p>
              </div>
            </div>
          </section>

          <section class="lp-sec lp-sec-flush" data-testid="landing-bots">
            <div class="lp-wrap lp-decode">
              <div>
                <div class="lp-label lp-rv">{t('landing.bots.label')}</div>
                <h2 class="lp-big">
                  <Ln>{t('landing.bots.l1')}</Ln>
                  <Ln d={1} class="lp-dim">
                    {t('landing.bots.l2')}
                  </Ln>
                </h2>
                <p class="lp-intro lp-rv">{t('landing.bots.intro')}</p>
                <p class="lp-intro lp-rv lp-links">
                  <a href={`${REPO_URL}/tree/master/crates/kob-cli`}>{t('landing.bots.cli')}</a>
                  <a href={`${REPO_URL}/blob/master/docs/api.md`}>{t('landing.bots.api')}</a>
                  <a href={`${REPO_URL}/tree/master/tools/kob-mcp`}>{t('landing.bots.mcp')}</a>
                </p>
              </div>
              <div class="lp-rv lp-d1">
                <div class="lp-tx lp-code" role="img" aria-label={t('landing.bots.aria')}>
                  <div class="lp-tx-h">
                    <span>{t('landing.bots.head')}</span>
                    <b>{t('landing.bots.json')}</b>
                  </div>
                  <pre>{botExample(network)}</pre>
                </div>
              </div>
            </div>
          </section>

          <section class="lp-sec lp-sec-flush">
            <div class="lp-wrap">
              <div class="lp-label lp-rv">{t('landing.trust.label')}</div>
              <h2 class="lp-big">
                <Ln>{t('landing.trust.l1')}</Ln>
                <Ln d={1} class="lp-dim">
                  {t('landing.trust.l2')}
                </Ln>
              </h2>
              <div class="lp-ledger">
                <Row k={t('landing.trust.admin')} v={t('landing.trust.none')} vClass="lp-none">
                  {t('landing.trust.admin.body')}
                </Row>
                <Row k={t('landing.trust.oracle')} v={t('landing.trust.none')} vClass="lp-none">
                  {t('landing.trust.oracle.body')}
                </Row>
                <Row k={t('landing.trust.custody')} v={t('landing.trust.none')} vClass="lp-none">
                  {t('landing.trust.custody.body')}
                </Row>
                <Row k={t('landing.trust.operator')} v={t('landing.trust.none')} vClass="lp-none">
                  {t('landing.trust.operator.body', { site })}
                </Row>
                <Row k={t('landing.trust.offswitch')} v={t('landing.trust.none')} vClass="lp-none">
                  <span data-testid="landing-offswitch">{t('landing.trust.offswitch.body')}</span>
                </Row>
                <Row k={t('landing.trust.source')} v={t('landing.trust.none')} vClass="lp-none">
                  {t('landing.trust.source.body')} <a href={REPO_URL}>{t('landing.trust.source.link')}</a>
                </Row>
                <Row k={t('landing.trust.audit')} v={t('landing.trust.none')} vClass="lp-none">
                  <span data-testid="landing-audit">{net.auditBody}</span>
                  <span class="lp-links lp-lr-links">
                    {feedbackActions().map((a) => (
                      <a key={a.key} href={a.href} data-testid={a.testid}>
                        {t(a.key)}
                      </a>
                    ))}
                  </span>
                  <span class="lp-lr-note" data-testid="landing-audit-note">
                    {t('landing.trust.audit.note')}
                  </span>
                </Row>
              </div>
            </div>
          </section>

          <section class="lp-final">
            <div class="lp-wrap">
              <div class="lp-final-head" ref={finalHead} data-testid="landing-final-head">
                <h2>
                  <Ln>{t('landing.final.l1')}</Ln>
                  <Ln d={1} class="lp-accent">
                    {t('landing.final.l2')}
                  </Ln>
                </h2>
                <span class="lp-mini lp-rv" aria-hidden="true">
                  <Logo />
                </span>
              </div>
              <Ctas class="lp-rv lp-d2" appLinks={appLinks} />
            </div>
          </section>
        </main>
      </div>
      {props.footer}
    </>
  );
}
