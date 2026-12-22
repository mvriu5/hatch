const {GenericContainer,Wait}=require("testcontainers");
(async()=>{
 const name=process.argv[2];
 const container=await new GenericContainer("nginx:1.31.10-alpine-otel")
   .withName(name).withWaitStrategy(Wait.forLogMessage(/start worker processes/))
   .withStartupTimeout(30000).start();
 try {
   const result=await container.exec(["nginx","-v"]);
   if(result.exitCode!==0)throw Error("exec failed");
   console.log("Testcontainers OK");
 } finally {await container.stop();}
})().catch(e=>{console.error(e);process.exitCode=1});
