// Local relay for Chrome native messaging. No browser profile or network access.
// The pipe has a fresh random name and is accessible only to the current user.
using System;
using System.IO;
using System.IO.Pipes;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Threading;
using System.Text;

class Relay {
    static readonly Stream output = Console.OpenStandardOutput();
    static readonly object sync = new object();
    static NamedPipeServerStream peer;
    static string file, ticket;
    static byte[] ReadFrame(Stream s) {
        byte[] size = ReadBytes(s,4);
        int length = BitConverter.ToInt32(size,0);
        if (length <= 0 || length > 900000) throw new InvalidDataException();
        return ReadBytes(s,length);
    }
    static byte[] ReadBytes(Stream s,int size) {
        byte[] bytes = new byte[size];
        for (var at=0; at<size;) {
            int n=s.Read(bytes,at,size-at);
            if(n==0)throw new EndOfStreamException();
            at+=n;
        }
        return bytes;
    }
    static void Send(Stream stream,byte[] payload) {
        stream.Write(BitConverter.GetBytes(payload.Length),0,4);
        stream.Write(payload,0,payload.Length);
        stream.Flush();
    }
    static void Notice(string msg) {
        Send(output,Encoding.UTF8.GetBytes("{\"bridge\":\""+msg+"\"}"));
    }
    static void Accept() {
        try {
            var who=WindowsIdentity.GetCurrent().User;
            var acl=new PipeSecurity();
            acl.SetAccessRuleProtection(true,false);
            acl.AddAccessRule(new PipeAccessRule(who, PipeAccessRights.FullControl,AccessControlType.Allow));
            // Keep the random endpoint constant until the user disconnects Chrome.
            using(var pipe=new NamedPipeServerStream(ticket, PipeDirection.InOut,1,PipeTransmissionMode.Byte,
                   PipeOptions.Asynchronous,65536,65536,acl)) {
                File.WriteAllText(file,ticket);
                Notice("ready");
                while(true) {
                    pipe.WaitForConnection();
                    lock(sync)peer=pipe;
                    Notice("open");
                    try {
                        while(true)Send(output,ReadFrame(pipe));
                    }catch(IOException){}
                    lock(sync)peer=null;
                    Notice("end");
                    pipe.Disconnect();
                }
            }
        }catch(Exception){Environment.Exit(2);}
    }
    static int Main(string[] args) {
        if(args.Length==0 || args[0]!="chrome-extension://EXTENSION_ID/")return 1;
        var name="Local\\CortanaChrome_"+args[0].Split('/')[2];
        bool first;
        using(var gate=new Mutex(true,name,out first)) {
            if(!first)return 2;
            file=Path.Combine(AppDomain.CurrentDomain.BaseDirectory,"session.pipe");
            ticket="cortana-daily-"+Guid.NewGuid().ToString("N");
            try {
                var accept=new Thread(Accept);accept.IsBackground=true;accept.Start();
                var input=Console.OpenStandardInput();
                while(true){
                    byte[] payload=ReadFrame(input);
                    lock(sync)if(peer!=null)try{Send(peer,payload);}catch(IOException){}
                }
            } catch(EndOfStreamException){return 0;}catch(Exception){return 3;}
            finally {
                try{if(File.ReadAllText(file)==ticket)File.Delete(file);}catch(IOException){}
                gate.ReleaseMutex();
            }
        }
    }
}
