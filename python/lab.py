"""Version 1 JSON subprocess protocol. No external model service."""
import argparse, csv, datetime as dt, hashlib, json, os, pathlib, sys, urllib.request, urllib.parse
import numpy as np
import ssl, certifi
HTTPS_CONTEXT=ssl.create_default_context(cafile=certifi.where())
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError("Authenticated data redirects are refused")
HTTPS_OPENER=urllib.request.build_opener(NoRedirect(),urllib.request.HTTPSHandler(context=HTTPS_CONTEXT))
ROOT = pathlib.Path(__file__).resolve().parents[1]
# Local secrets only; never print configuration or headers.
if (ROOT/'.env').exists():
    for line in (ROOT/'.env').read_text().splitlines():
        if '=' in line and not line.lstrip().startswith('#'):
            key, value = line.split('=', 1)
            os.environ.setdefault(key.strip(), value.strip().strip(chr(34)).strip(chr(39)))
FEATURES = ['return_1d', 'momentum_5d', 'momentum_20d', 'volatility_20d', 'distance_sma20']
def features(bars, i):
    c = np.array([float(b['c']) for b in bars[:i+1]])
    r = c[1:]/c[:-1]-1
    return [r[-1], c[-1]/c[-6]-1, c[-1]/c[-21]-1, float(np.std(r[-20:])), c[-1]/np.mean(c[-20:])-1]
def samples(bars):
    # Signal after close t; fill next open; exit following open: one-session horizon.
    return [(i, features(bars,i), bars[i+2]['o']/bars[i+1]['o']-1) for i in range(20,len(bars)-2)]
def fit(rows):
    x=np.array([r[1] for r in rows]); y=np.array([r[2] for r in rows])
    mean=x.mean(0); std=x.std(0); std[std<1e-8]=1
    z=(x-mean)/std; z=np.column_stack([np.ones(len(z)),z])
    penalty=np.eye(z.shape[1])*10; penalty[0,0]=0
    coef=np.linalg.solve(z.T@z+penalty,z.T@y)
    return {'mean':mean.tolist(),'std':std.tolist(),'coef':coef.tolist()}
def score(model,x):
    return float(np.dot(np.r_[1,(np.array(x)-model['mean'])/model['std']],model['coef']))
def load(path):
    obj=json.loads(pathlib.Path(path).read_text())
    if obj.get('synthetic') or obj.get('adjustment')!='all' or obj.get('feed')!='iex':
        raise ValueError('Historical mode requires real IEX, all-adjusted OHLC data')
    for symbol,bars in obj['bars'].items():
        if len(bars)<150: raise ValueError(f'{symbol}: need at least 150 daily sessions')
        if [b['t'] for b in bars]!=sorted(set(b['t'] for b in bars)): raise ValueError('Unsorted/duplicate timestamps')
        for b in bars:
            if min(b['o'],b['c'])<=0: raise ValueError('Nonpositive prices')
    return obj
def metrics(curve, turnover):
    peak=curve[0]; dd=0
    for v in curve: peak=max(peak,v); dd=min(dd,v/peak-1)
    return {'return_pct':100*(curve[-1]/curve[0]-1),'drawdown_pct':100*dd,'turnover':turnover,'final_value':curve[-1]}
def evaluate(data,model,start,end):
    symbols=sorted(data); dates=sorted(set.intersection(*[set(b['t'] for b in data[s]) for s in symbols]))
    aligned={s:[{b['t']:b for b in data[s]}[d] for d in dates] for s in symbols}
    results={}
    for strategy in ['ml','rule','benchmark']:
        cash=10000.; qty={s:0. for s in symbols}; curves=[cash]; turnover=0.
        for i in range(max(20,start),min(end,len(dates)-2)):
            equity=cash+sum(qty[s]*aligned[s][i+1]['o'] for s in symbols)
            targets={s:0.2 if strategy=='benchmark' or (score(model,features(aligned[s],i))>0.001 if strategy=='ml' else aligned[s][i]['c']>np.mean([b['c'] for b in aligned[s][i-19:i+1]])) else 0. for s in symbols}
            if strategy=='benchmark' and i>max(20,start): targets=None
            if targets:
                desired={s:equity*targets[s]/(aligned[s][i+1]['o']*1.001) for s in symbols}
                for side in ['sell','buy']:
                    for s in symbols:
                        delta=desired[s]-qty[s]; delta=max(0.,delta) if targets[s]>0 else delta; p=aligned[s][i+1]['o']; cost=0.001 # 10bp each way incl fees/slippage
                        if side=='sell' and delta<0: cash+=-delta*p*(1-cost); turnover+=-delta*p/10000; qty[s]+=delta
                        if side=='buy' and delta>0:
                            n=min(delta,cash/(p*(1+cost)));cash-=n*p*(1+cost);qty[s]+=n;turnover+=n*p/10000
            curves.append(cash+sum(qty[s]*aligned[s][i+2]['o'] for s in symbols))
        results[strategy]={**metrics(curves,turnover),'curve':curves}
    return results

def train(path):
    obj=load(path); bars=obj['bars']; dates=sorted(set.intersection(*[set(b['t'] for b in v) for v in bars.values()]))
    aligned={s:[{b['t']:b for b in v}[d] for d in dates] for s,v in bars.items()}
    a=int(len(dates)*.6); b=int(len(dates)*.8)
    # Purge two sessions at each boundary; label's exit may not cross the split.
    rows=[r for v in aligned.values() for r in samples(v) if r[0]+2<a]
    model=fit(rows); digest=hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()
    model.update(protocol=1,universe=sorted(bars),version=dt.datetime.now(dt.timezone.utc).strftime('%Y%m%dT%H%M%SZ')+'-'+digest[:8],trained_at=dt.datetime.now(dt.timezone.utc).isoformat(),features=FEATURES,dataset_sha256=digest,dataset_range=[dates[0],dates[-1]],train_end=dates[a-1],validation_range=[dates[a],dates[b-1]],test_range=[dates[b],dates[-1]],parameters={'ridge':10,'threshold':.001,'horizon_sessions':1,'cost_bps_each_way':10},validation=evaluate(aligned,model,a,b-2),test=evaluate(aligned,model,b,len(dates)-2))
    out=ROOT/'models'/f"{model['version']}.json";out.parent.mkdir(exist_ok=True);out.write_text(json.dumps(model,indent=2));print(json.dumps({'candidate':str(out),'test':model['test']}))

def fetch(start,end,symbols):
    headers={'APCA-API-KEY-ID':os.environ['APCA_API_KEY_ID'],'APCA-API-SECRET-KEY':os.environ['APCA_API_SECRET_KEY']};bars={s:[] for s in symbols};token=None
    while True:
        q=dict(symbols=','.join(symbols),timeframe='1Day',start=start,end=end,feed='iex',adjustment='all',limit=10000,sort='asc')
        if token:q['page_token']=token
        req=urllib.request.Request('https://data.alpaca.markets/v2/stocks/bars?'+urllib.parse.urlencode(q),headers=headers)
        with HTTPS_OPENER.open(req,timeout=30) as response: page=json.load(response)
        for s,v in page.get('bars',{}).items():bars[s].extend(v)
        token=page.get('next_page_token')
        if not token:break
    obj={'protocol':1,'synthetic':False,'source':'Alpaca','feed':'iex','adjustment':'all','retrieved_at':dt.datetime.now(dt.timezone.utc).isoformat(),'bars':bars}
    (ROOT/'data/history.json').write_text(json.dumps(obj));print('Saved data/history.json (real IEX, limited exchange coverage)')
def protocol(req):
    if req.get('protocol')!=1:raise ValueError('Unsupported protocol')
    if req['action']=='calendar':
        import exchange_calendars as xc
        import pandas as pd
        now=pd.Timestamp(req['now']);cal=xc.get_calendar('XNYS',start='2000-01-01',end='2035-12-31');day=now.tz_convert('America/New_York').date().isoformat()
        sessions=cal.sessions_in_range(day,(now+pd.Timedelta(days=10)).date().isoformat())
        for session in sessions:
            op=cal.session_open(session);cl=cal.session_close(session)
            if now<cl:
                inside=op<=now<cl; slot=int((now-op).total_seconds()//1800) if inside else -1
                next_at=op+pd.Timedelta(seconds=(slot+1)*1800) if inside else op
                if next_at>=cl: next_at=cal.session_open(cal.next_session(session))
                return {'protocol':1,'open':inside,'session':str(session.date()),'open_at':op.isoformat(),'close_at':cl.isoformat(),'slot':slot,'next':next_at.isoformat(),'previous_session':str(cal.previous_session(session).date())}
        raise ValueError('Calendar unavailable')
    if req['action']=='infer':
        model=json.loads((ROOT/'models/active.json').read_text());out={}
        if model['dataset_range'][1][:10]>=req['session']:raise ValueError('Model contains data from this or a future trading session')
        if set(model['universe'])!=set(req['bars']):raise ValueError('Model universe mismatch; retrain explicitly')
        for s,bars in req['bars'].items():
            if len(bars)<21:raise ValueError('Insufficient features')
            if bars[-1]['t'][:10]!=req['cutoff']:raise ValueError('Daily signal is stale or incomplete')
            x=features(bars,len(bars)-1);pred=score(model,x)
            out[s]={'score':pred,'features':dict(zip(FEATURES,x)),'ml':pred>0.001,'rule':x[-1]>0}
        return {'protocol':1,'signals':out,'model_version':model['version']}
    raise ValueError('Unknown action')
if __name__=='__main__':
    p=argparse.ArgumentParser();p.add_argument('command',choices=['protocol','fetch','train','backtest','activate']);p.add_argument('--data',default=str(ROOT/'data/history.json'));p.add_argument('--start',default='2020-01-01');p.add_argument('--end',default=(dt.date.today()-dt.timedelta(days=1)).isoformat());p.add_argument('--symbols',default='SPY,QQQ,IWM,DIA,TLT');p.add_argument('--model');a=p.parse_args()
    if a.command=='protocol':print(json.dumps(protocol(json.load(sys.stdin))))
    elif a.command=='fetch':fetch(a.start,a.end,a.symbols.split(','))
    elif a.command=='train':train(a.data)
    elif a.command=='activate':
        import shutil
        m=json.loads(pathlib.Path(a.model).read_text());assert m['protocol']==1 and 'test' in m
        shutil.copyfile(a.model,ROOT/'models/active.json');print('Activated explicitly selected candidate')
    else:
        obj=load(a.data);m=json.loads(pathlib.Path(a.model or ROOT/'models/active.json').read_text());dates=sorted(set.intersection(*[set(b['t'] for b in v) for v in obj['bars'].values()]));start=dates.index(m['test_range'][0]);print(json.dumps(evaluate(obj['bars'],m,start,len(dates)-2),indent=2))
