import { AudioPlayer } from "@kithara/player";

type Typed<T> = 0 extends (1 & T) ? never : T;

const player: Typed<AudioPlayer> = new AudioPlayer();
const track: Typed<ReturnType<AudioPlayer["append"]>> = player.append("https://example.com/song.mp3");
const id: number = track;
player.select(id);
player.play();
player.tick();
const position: number = player.currentTimeMs();
player.seek(position);
player.pause();
player.free();
