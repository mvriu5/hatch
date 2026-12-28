// Build with scripts/package.ps1. No SDK or PowerShell is needed on the target.
using System;
using System.IO;
using System.Linq;
using System.Net;
using System.Reflection;
using System.Diagnostics;
using System.Security.Cryptography;
using System.Runtime.InteropServices;
using Microsoft.Win32;

[assembly: AssemblyTitle("Hatch Setup")]
[assembly: AssemblyVersion("0.4.0.0")]
class Setup {
    const string Image = "https://releases.ubuntu.com/24.04.5/ubuntu-24.04.5-wsl-amd64.wsl";
    const string Digest = "bb415d824822c4b878125729af451a5d18fb13d1cf5cbed9a7393ad64ac6039e";
    const string Lxss = @"Software\Microsoft\Windows\CurrentVersion\Lxss";
    static string root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"Hatch");
    static string work, distro;
    static string wsl = Path.Combine(Environment.SystemDirectory,"wsl.exe");
    static string exe = Assembly.GetExecutingAssembly().Location;
    static string Quote(string s) { return "\"" + s + "\""; }

    static int Run(string file, string args, bool admin = false) {
        var info = new ProcessStartInfo(file,args) { UseShellExecute=admin, WorkingDirectory=root };
        if (admin) info.Verb="runas";
        using (var p=Process.Start(info)) { p.WaitForExit(); return p.ExitCode; }
    }
    static void Check(int code, string step) {
        if (code != 0) throw new Exception(step + " failed (" + code + ").");
    }
    static int Linux(string args) {
        return Run(wsl,"-d "+distro+" -u root --cd "+Quote(work)+" --exec "+args);
    }
    static void Extract(string name) {
        using (var src=Assembly.GetExecutingAssembly().GetManifestResourceStream(name))
        using (var dest=File.Open(Path.Combine(work,name), FileMode.CreateNew, FileAccess.Write))
            src.CopyTo(dest);
    }
    static string Registration(string name) {
        using (var key=Registry.CurrentUser.OpenSubKey(Lxss)) {
            if (key!=null) foreach (string id in key.GetSubKeyNames()) {
                using (var d=key.OpenSubKey(id)) {
                    if (d==null || !name.Equals(d.GetValue("DistributionName") as string,StringComparison.OrdinalIgnoreCase)) continue;
                    if (!object.Equals(d.GetValue("Version"),2)) throw new Exception(name+" requires WSL 2.");
                    return id;
                }
            }
        }
        return null;
    }
    static bool Ready(bool resumed) {
        if (!File.Exists(wsl)) throw new Exception("Windows 11 x64 with wsl.exe is required.");
        if (Run(wsl,"--version")==0 && Run(wsl,"--status")==0) return true;
        if (resumed) throw new Exception("Check hardware virtualization and Windows Update, then run Setup again.");
        Console.WriteLine("Installing WSL 2. Approve the Windows prompt if requested.");
        int code=Run(wsl,"--install --no-distribution",true);
        if (code!=3010 && code!=0) Check(code,"WSL installation");
        // WSL can report its version before the new virtualization features are active.
        var resume=Path.Combine(root,"HatchSetup.exe");
        if (!String.Equals(exe,resume,StringComparison.OrdinalIgnoreCase)) File.Copy(exe,resume,true);
        using (var k=Registry.CurrentUser.CreateSubKey(@"Software\Microsoft\Windows\CurrentVersion\RunOnce"))
            k.SetValue("HatchSetup",Quote(resume)+" --resume");
        Console.WriteLine("Restart Windows. Setup will continue at your next sign-in.");
        return false;
    }
    static void Provision() {
        string parent=Path.Combine(root,"Distributions");
        Directory.CreateDirectory(parent);
        string location=Path.Combine(parent,distro);
        string receipt=location+".json";
        string id;
        if (!File.Exists(receipt)) {
            if (Registration(distro)!=null || Directory.Exists(location))
                throw new Exception("Unmanaged "+distro+" instance or folder. No changes made.");
            Console.WriteLine("Downloading Ubuntu 24.04 for WSL (389 MB)...");
            string archive=Path.Combine(work,"ubuntu.tar.gz");
            ServicePointManager.SecurityProtocol=SecurityProtocolType.Tls12;
            using (var client=new WebClient()) client.DownloadFile(Image,archive);
            using (var data=File.OpenRead(archive))
            using (var hash=SHA256.Create()) {
                var value=BitConverter.ToString(hash.ComputeHash(data)).Replace("-","").ToLowerInvariant();
                if (value!=Digest) throw new Exception("Ubuntu SHA-256 mismatch. Import cancelled.");
                Check(Run(wsl,"--import "+distro+" "+Quote(location)+" "+Quote(archive)+" --version 2"),"WSL import");
            }
            id=Guid.NewGuid().ToString("N");
            Check(Linux("/bin/sh setup-linux.sh mark "+id),"Instance marker");
            using (var f=new StreamWriter(File.Open(receipt,FileMode.CreateNew)))
                f.WriteLine("{\"name\":\""+distro+"\",\"id\":\""+id+"\",\"sha256\":\""+Digest+"\"}");
        }
        var state=new System.Web.Script.Serialization.JavaScriptSerializer().Deserialize<System.Collections.Generic.Dictionary<string,string>>(File.ReadAllText(receipt));
        id=state["id"];
        Guid valid;
        if (state["name"]!=distro || !Guid.TryParseExact(id,"N",out valid) || Registration(distro)==null)
            throw new Exception("Invalid Hatch registration.");
        Check(Linux("/bin/sh setup-linux.sh verify "+id),"Instance identity");
        Check(Linux("/bin/sh bootstrap-distro.sh"),"Ubuntu dependencies");
    }

    [DllImport("user32.dll",CharSet=CharSet.Unicode)]
    static extern IntPtr SendMessageTimeout(IntPtr hwnd,uint msg,UIntPtr wp,string lp,uint flags,uint timeout,out UIntPtr result);
    static void Publish(string cli) {
        var bin=Path.Combine(root,"bin");
        Directory.CreateDirectory(bin);
        string target=Path.Combine(bin,"hatch.exe");
        if (File.Exists(target)) File.Replace(cli,target,target+".previous");
        else File.Move(cli,target);
        using (var key=Registry.CurrentUser.CreateSubKey("Environment")) {
            string path=(string)key.GetValue("Path","",RegistryValueOptions.DoNotExpandEnvironmentNames);
            if (!path.Split(';').Any(p=>String.Equals(Environment.ExpandEnvironmentVariables(p).TrimEnd('\\'),bin,StringComparison.OrdinalIgnoreCase)))
                key.SetValue("Path",bin+(path.Length==0?"":";"+path),RegistryValueKind.ExpandString);
            key.SetValue("HATCH_DISTRO",distro);
        }
        File.WriteAllText(Path.Combine(root,"setup-instance"),distro+" "+Registration(distro));
        UIntPtr result;
        SendMessageTimeout(new IntPtr(0xffff),0x1a,UIntPtr.Zero,"Environment",2,2000,out result);
    }

    static int Install(string mode) {
        bool test=mode=="--test-fresh";
        if (test) root=Path.Combine(root,"SetupTest");
        Directory.CreateDirectory(root);
        work=Directory.CreateDirectory(Path.Combine(root,"stage-"+Guid.NewGuid().ToString("N"))).FullName;
        try {
            foreach (var name in new[]{"hatch.exe","hatch-linux","setup-linux.sh","install-tools.sh","bootstrap-distro.sh"}) Extract(name);
            if (!Ready(mode=="--resume" || test)) return 3010;
            string saved=Path.Combine(root,"setup-instance");
            distro=test?"Hatch-SetupTest":"Hatch";
            if (!test && File.Exists(saved)) {
                string[] fields=File.ReadAllText(saved).Split(' ');
                if (fields.Length!=2 || (fields[0]!="Ubuntu" && fields[0]!="Hatch") || Registration(fields[0])!=fields[1])
                    throw new Exception("Saved WSL registration changed. Refusing to switch catalogs.");
                distro=fields[0];
            } else if (mode=="--upgrade-ubuntu") distro="Ubuntu";
            Console.WriteLine("Installing Hatch Core in "+distro);
            if (distro=="Ubuntu") {
                if (Registration(distro)==null) throw new Exception("Ubuntu not registered.");
                Check(Linux("/usr/bin/test -x /opt/hatch/hatch-core-linux"),"Existing Hatch installation");
            } else Provision();
            if (Process.GetProcessesByName("hatch").Length!=0 && !test)
                throw new Exception("Close running Hatch clients and daemons and retry.");
            Check(Linux("/bin/sh setup-linux.sh install"),"Worker installation");
            string cli=Path.Combine(work,"hatch.exe");
            Environment.SetEnvironmentVariable("HATCH_DISTRO",distro);
            Environment.SetEnvironmentVariable("HATCH_PIPE",null);
            Environment.SetEnvironmentVariable("HATCH_LINUX",null);
            Check(Run(cli,"core ps -q"),"Windows client");
            if (distro!="Ubuntu" && !File.Exists(saved)) {
                if (Linux("/bin/sh setup-linux.sh has-busybox")!=0)
                    Check(Run(cli,"core pull busybox:1.37"),"Registry check");
                Check(Run(cli,"core run --rm busybox:1.37 /bin/busybox echo Hatch-ready"),"Container check");
            }
            if (!test) Publish(cli);
            Console.WriteLine(test?"Fresh installation test passed.":"Hatch installed. Open a new terminal and run hatch core ps.");
            return 0;
        } finally {
            for (int retry=0; retry<12; retry++) {
                try { Directory.Delete(work,true); break; }
                catch (DirectoryNotFoundException) { break; }
                catch (IOException) {
                    if (retry==11) Console.Error.WriteLine("Temporary directory still in use: "+work);
                    else System.Threading.Thread.Sleep(250);
                }
            }
        }
    }
    static int Main(string[] args) {
        int code=1;
        try {
            if (args.Length>1 || (args.Length==1 && !new[]{"--test-fresh","--upgrade-ubuntu","--resume","--silent"}.Contains(args[0])))
                throw new Exception("Unexpected setup option.");
            using (var mutex=new System.Threading.Mutex(false,@"Local\HatchCoreInstaller")) {
                if (!mutex.WaitOne(0)) throw new Exception("Setup already running.");
                try { code=Install(args.FirstOrDefault()); } finally { mutex.ReleaseMutex(); }
            }
        } catch (Exception e) { Console.Error.WriteLine("Hatch Setup: "+e.Message); }
        if (args.Length==0 || args[0]=="--resume") {
            Console.WriteLine("Press Enter to close.");
            Console.ReadLine();
        }
        return code;
    }
}
