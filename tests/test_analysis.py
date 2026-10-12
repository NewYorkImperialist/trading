import datetime as dt, importlib.util, json, pathlib, unittest
ROOT=pathlib.Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location('lab',ROOT/'python/lab.py');lab=importlib.util.module_from_spec(spec);spec.loader.exec_module(lab)
def fixture(n=300):
    return [{'t':(dt.date(2023,1,1)+dt.timedelta(days=i)).isoformat(),'o':100+i*.1,'c':100+i*.1+.03} for i in range(n)]
class AnalysisTests(unittest.TestCase):
    def test_no_future_features(self):
        b=fixture();x=lab.features(b,50);b[51]['c']=1e9;self.assertEqual(x,lab.features(b,50))
    def test_label_execution_after_signal(self):
        b=fixture();i,x,y=lab.samples(b)[0];self.assertEqual(i,20);self.assertEqual(y,b[22]['o']/b[21]['o']-1)
    def test_purge_overlap(self):
        a=180;rows=[r for r in lab.samples(fixture()) if r[0]+2<a];self.assertLess(max(r[0]+2 for r in rows),a)
    def test_train_preprocessing(self):
        b=fixture();rows=lab.samples(b)[:100];m=lab.fit(rows);b[-1]['c']=1e10;self.assertEqual(m,lab.fit(lab.samples(b)[:100]))
    def test_calendar_holiday_early_close_dst(self):
        def cal(now):return lab.protocol({'protocol':1,'action':'calendar','now':now})
        self.assertFalse(cal('2025-12-25T15:00:00Z')['open'])
        self.assertTrue(cal('2025-11-28T17:59:00Z')['open'])
        self.assertFalse(cal('2025-11-28T18:00:00Z')['open'])
        self.assertEqual(cal('2025-03-07T14:31:00Z')['open_at'],'2025-03-07T14:30:00+00:00')
        self.assertEqual(cal('2025-03-10T13:31:00Z')['open_at'],'2025-03-10T13:30:00+00:00')
    def test_no_missed_slot_replay(self):
        c=lab.protocol({'protocol':1,'action':'calendar','now':'2025-03-10T18:31:00Z'});self.assertEqual(c['slot'],10);self.assertEqual(c['next'],'2025-03-10T19:00:00+00:00')
    def test_protocol_version(self):
        with self.assertRaises(ValueError):lab.protocol({'protocol':2,'action':'calendar'})
    def test_costs_and_cash(self):
        b=fixture();data={'SPY':b};m=lab.fit(lab.samples(b)[:100]);r=lab.evaluate(data,m,180,250)
        self.assertEqual(set(r),{'ml','rule','benchmark'});self.assertGreater(r['benchmark']['turnover'],0);self.assertLess(r['benchmark']['turnover'],.201)
if __name__=='__main__':unittest.main()
