//! Model downloads, cloud transcription, LLM polishing, and the update check
//! all go through reqwest. This test reads the first TLS message of a request.

use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const SUPPORTED_GROUPS: u16 = 0x000a;
const X25519MLKEM768: u16 = 0x11ec;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        head
    }

    fn u8(&mut self) -> usize {
        usize::from(self.take(1)[0])
    }

    fn u16(&mut self) -> u16 {
        let bytes = self.take(2);
        u16::from_be_bytes([bytes[0], bytes[1]])
    }
}

fn offered_groups(client_hello: &[u8]) -> Vec<u16> {
    let mut hello = Reader(client_hello);
    hello.take(4 + 2 + 32); // handshake header, version, random
    let session_id = hello.u8();
    hello.take(session_id);
    let cipher_suites = hello.u16();
    hello.take(cipher_suites.into());
    let compression_methods = hello.u8();
    hello.take(compression_methods);
    let extensions = hello.u16();
    let mut extensions = Reader(hello.take(extensions.into()));
    while !extensions.0.is_empty() {
        let kind = extensions.u16();
        let len = extensions.u16();
        let mut body = Reader(extensions.take(len.into()));
        if kind == SUPPORTED_GROUPS {
            body.u16();
            return body
                .0
                .as_chunks()
                .0
                .iter()
                .map(|group| u16::from_be_bytes(*group))
                .collect();
        }
    }
    Vec::new()
}

#[tokio::test]
async fn https_prefers_a_post_quantum_key_exchange() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = tokio::spawn(client.get(url).send());

    let (mut stream, _) = listener.accept().await.unwrap();
    let mut record_header = [0; 5];
    stream.read_exact(&mut record_header).await.unwrap();
    let len = u16::from_be_bytes([record_header[3], record_header[4]]);
    let mut client_hello = vec![0; len.into()];
    stream.read_exact(&mut client_hello).await.unwrap();
    drop(stream);
    assert!(request.await.unwrap().is_err());

    assert_eq!(offered_groups(&client_hello).first(), Some(&X25519MLKEM768));
}
