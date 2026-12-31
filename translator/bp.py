# Reads Android.bp files and works out what a module needs.
import re,os,sys,json
TOK=re.compile(r'\s+|//[^\n]*|/\*.*?\*/|(?P<s>"(?:[^"\\]|\\.)*")|(?P<i>[A-Za-z_][\w.]*)|(?P<n>-?\d+)|(?P<o>\+=|[{}\[\]():,=+])',re.S)
def toks(t):
    p=0;o=[]
    while p<len(t):
        m=TOK.match(t,p)
        if not m: raise SyntaxError(t[p:p+60])
        p=m.end()
        if m.lastgroup: o.append((m.lastgroup,m.group()))
    return o
class R:
    def __init__(s,t): s.t=toks(t);s.p=0;s.v={}
    def pk(s): return s.t[s.p][1] if s.p<len(s.t) else None
    def nx(s): s.p+=1; return s.t[s.p-1]
    def val(s):
        a=s.atom()
        while s.pk()=='+': s.nx(); b=s.atom(); a=a+b if type(a)==type(b) else a
        return a
    def atom(s):
        k,x=s.nx()
        if k=='s': return json.loads(x)
        if k=='n': return int(x)
        if x=='[':
            l=[]
            while s.pk()!=']':
                l.append(s.val()); 
                if s.pk()==',': s.nx()
            s.nx(); return l
        if x=='{': return s.map('}')
        if x in('true','false'): return x=='true'
        if k=='i':
            if s.pk()=='(':  # select() and the like
                d=0
                while 1:
                    y=s.nx()[1]; d+=y=='('; d-=y==')'
                    if d==0: return []
            return s.v.get(x,[])
        raise SyntaxError(x)
    def map(s,e):
        m={}
        while s.pk()!=e:
            k=s.nx()[1].strip('"'); s.nx(); m[k]=s.val()
            if s.pk()==',': s.nx()
        s.nx(); return m
    def file(s):
        o=[]
        while s.p<len(s.t):
            n=s.nx()[1]; x=s.nx()[1]
            if x=='{': o.append((n,s.map('}')))
            elif x=='(': o.append((n,s.map(')')))
            elif x=='=': s.v[n]=s.val()
            else: s.v[n]=s.v.get(n,[])+s.val()
        return o
def merge(a,b):
    for k,v in b.items():
        if isinstance(v,dict): merge(a.setdefault(k,{}),v)
        elif isinstance(v,list): a[k]=a.get(k,[])+v
        else: a[k]=v
    return a
def load(root):
    M={}
    for d,ds,fs in os.walk(root):
        ds[:]=[x for x in ds if x!='.git']
        if 'Android.bp' in fs:
            for kind,m in R(open(os.path.join(d,'Android.bp'),encoding='utf8').read()).file():
                if 'name' in m: m['_dir']=os.path.relpath(d,root).replace('\\','/'); m['_kind']=kind; M[m['name']]=m
    return M
def flat(M,n,seen=None):
    """A module with its defaults, for 64-bit x86 Android"""
    m=M[n]; o={}
    def add(x,dr):
        for d in x.get('defaults',[]):
            if d in M: add(M[d],M[d]['_dir'])
        y={k:v for k,v in x.items() if k not in('defaults','arch','target','multilib')}
        for sub in (x.get('arch',{}).get('x86_64',{}),x.get('target',{}).get('android',{}),x.get('target',{}).get('android_x86_64',{}),x.get('multilib',{}).get('lib64',{}),x.get('target',{}).get('bionic',{})):
            y=merge(json.loads(json.dumps(y)),sub)
        merge(o,y)
    add(m,m['_dir']); o['_dir']=m['_dir'];o['_kind']=m['_kind'];o['name']=n
    ex=set(o.get('exclude_srcs',[])); 
    if 'srcs' in o: o['srcs']=[s for s in o['srcs'] if s not in ex]
    return o
