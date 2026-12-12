#!/usr/bin/env bash
# 生成 remux 与 core 的测试样本：ffmpeg 合成画面与正弦音，按 1 秒切成 HLS 分片，不含第三方内容。
# 除 files 外，每个目录是一条轨在一个不连续段组里的分片（fMP4 另带 init.mp4）；各节目的时间戳都从头开始，
# 前后拼接即构成 EXT-X-DISCONTINUITY。files 下是合并完整文件用的完整文件。需要带 libx264、libx265、libmp3lame、
# libaom、libvpx、libopus、libvorbis 的 ffmpeg 命令行；ts_he_aac、fmp4_aac_at、fmp4_he_aac 另要 macOS 上的 aac_at。
# 产物已提交到仓库，仅在需要重建时运行。
set -euo pipefail

DIR=$(cd "$(dirname "$0")" && pwd)
TMP=$(mktemp -d)
trap 'rm -rf -- "${TMP:?}"' EXIT

ff=(ffmpeg -hide_banner -loglevel error -y)
# 画面源 testsrc 是 RGB，不指定像素格式时 x264 编成 4:4:4
h264=(-c:v libx264 -preset veryfast -g 25 -b:v 150k -pix_fmt yuv420p)
aac=(-c:a aac -b:a 64k)

# 输入：$1 画面源，$2 尺寸，$3 正弦频率，$4 时长（秒）
source_args() {
  echo "-f lavfi -i $1=size=$2:rate=25 -f lavfi -i sine=frequency=$3:sample_rate=48000 -t $4"
}

# TS 分片：$1 目录名，其余为编码参数；只保留分片，丢弃播放列表
ts_segments() {
  local name=$1
  shift
  rm -rf -- "${DIR:?}/$name"
  mkdir -p "$DIR/$name"
  "${ff[@]}" "$@" -f hls -hls_time 1 -hls_playlist_type vod \
    -hls_segment_filename "$DIR/$name/seg%d.ts" "$TMP/$name.m3u8"
}

# fMP4 音视频分流：$1 目录名，其余为输入参数；产出 <目录>/video 与 <目录>/audio，各含 init.mp4 与 seg*.m4s
fmp4_split() {
  local name=$1
  shift
  local out=$TMP/$name
  "${ff[@]}" "$@" "${h264[@]}" "${aac[@]}" -map 0:v -map 1:a \
    -f hls -hls_segment_type fmp4 -hls_time 1 -hls_playlist_type vod \
    -var_stream_map "v:0,agroup:aud a:0,agroup:aud" -master_pl_name master.m3u8 \
    -hls_fmp4_init_filename init.mp4 -hls_segment_filename "$out/%v/seg%d.m4s" "$out/%v/index.m3u8"
  rm -rf -- "${DIR:?}/$name"
  for v in 0 1; do
    local track=$([[ $v == 0 ]] && echo video || echo audio)
    mkdir -p "$DIR/$name/$track"
    mv "$out/$v/init_$v.mp4" "$DIR/$name/$track/init.mp4"
    mv "$out/$v"/seg*.m4s "$DIR/$name/$track/"
  done
}

# fMP4 单轨（画面与声音在同一个分片里）：$1 目录名，其余为输入与编码参数；产出 <目录>/init.mp4 与 seg*.m4s
fmp4_muxed() {
  local name=$1
  shift
  local out=$TMP/$name
  mkdir -p "$out"
  "${ff[@]}" "$@" -f hls -hls_segment_type fmp4 -hls_time 1 -hls_playlist_type vod \
    -hls_fmp4_init_filename init.mp4 -hls_segment_filename "$out/seg%d.m4s" "$out/index.m3u8"
  rm -rf -- "${DIR:?}/$name"
  mkdir -p "$DIR/$name"
  mv "$out/init.mp4" "$out"/seg*.m4s "$DIR/$name/"
}

# 节目 A：2 秒；节目 B：1 秒，画面与音高不同
read -r -a a_src <<< "$(source_args testsrc2 320x180 440 2)"
read -r -a b_src <<< "$(source_args testsrc 320x180 880 1)"

ts_segments ts_a "${a_src[@]}" "${h264[@]}" "${aac[@]}"
ts_segments ts_b "${b_src[@]}" "${h264[@]}" "${aac[@]}"
fmp4_split fmp4_a "${a_src[@]}"
# B 的视频轨 handler 名不同：init 段不同而样本描述相同，测试据此核对每组用的 init 段
fmp4_split fmp4_b "${b_src[@]}" -metadata:s:v:0 handler_name=ProgramB

# 编码与参数：分辨率与前面的组不同（合并应报参数变化）；HEVC、AC-3、E-AC-3（5.1 声道）、MP3、MP2（支持）；8 kHz 的
# MP3 与 TS 里的 Opus 音频（不支持）
read -r -a small_src <<< "$(source_args testsrc2 160x90 440 1)"
ts_segments ts_small "${small_src[@]}" "${h264[@]}" "${aac[@]}"
read -r -a one_src <<< "$(source_args testsrc2 320x180 440 1)"
ts_segments ts_hevc "${one_src[@]}" -c:v libx265 -preset ultrafast -x265-params log-level=error -g 25 -b:v 150k "${aac[@]}"
# HEVC 开放 GOP：4 秒纯视频按 2 秒切成两片，第二片以 CRA 开头，解码顺序在它之后、呈现在它之前的前导帧（RASL）参考
# 第一片的帧
rm -rf -- "${DIR:?}/ts_hevc_open_gop"
mkdir -p "$DIR/ts_hevc_open_gop"
"${ff[@]}" -f lavfi -i testsrc2=size=320x180:rate=25 -t 4 -c:v libx265 -preset veryfast \
  -x265-params log-level=error:open-gop=1:keyint=50:min-keyint=50:scenecut=0:bframes=3 -pix_fmt yuv420p -b:v 150k -an \
  -f hls -hls_time 2 -hls_playlist_type vod -hls_segment_filename "$DIR/ts_hevc_open_gop/seg%d.ts" "$TMP/open_gop.m3u8"
ts_segments ts_mp3 "${one_src[@]}" "${h264[@]}" -c:a libmp3lame -b:a 64k
ts_segments ts_ac3 "${one_src[@]}" "${h264[@]}" -c:a ac3 -ac 6 -b:a 384k
ts_segments ts_eac3 "${one_src[@]}" "${h264[@]}" -c:a eac3 -ac 6 -b:a 384k
ts_segments ts_mp2 "${one_src[@]}" "${h264[@]}" -c:a mp2 -b:a 64k
ts_segments ts_mp3_8k "${one_src[@]}" "${h264[@]}" -c:a libmp3lame -ar 8000 -b:a 16k
ts_segments ts_opus "${one_src[@]}" "${h264[@]}" -c:a libopus -b:a 48k
# 同一 TS 第二路是 8 kHz MP3，第一路 AAC 可单独写入 MP4
"${ff[@]}" -i "$DIR/benchmark/base.mp4" -map 0:v:0 -map 0:a:0 -map 0:a:1 -t 1 -c copy \
  -c:a:1 libmp3lame -ar:a:1 8000 -b:a:1 24k -f mpegts "$DIR/benchmark/mixed.ts"
# 音频晚 1.2 秒开始的 3 秒节目（MP3）：第一个分片里没有音频包，只看它探测不出音频的参数
ts_segments ts_late_audio -f lavfi -i testsrc2=size=320x180:rate=25 -itsoffset 1.2 -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -t 3 -map 0:v -map 1:a "${h264[@]}" -c:a libmp3lame -b:a 64k
# 音频第 8.5 秒才出现的 10 秒单片（MP3）：FFmpeg 默认只探测 7 秒，要按声明的时长探测完整片才探测得出音频
rm -rf -- "${DIR:?}/ts_audio_late_in_segment"
mkdir -p "$DIR/ts_audio_late_in_segment"
"${ff[@]}" -f lavfi -i testsrc2=size=160x90:rate=25 -itsoffset 8.5 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 10 \
  -map 0:v -map 1:a -c:v libx264 -preset veryfast -g 25 -b:v 40k -pix_fmt yuv420p -c:a libmp3lame -b:a 32k -f mpegts \
  "$DIR/ts_audio_late_in_segment/seg0.ts"
# 只出现在 fMP4 里的编码：AV1 与 Opus、VP9 与 FLAC、H.264 与 ALAC
read -r -a tiny_src <<< "$(source_args testsrc2 160x90 440 2)"
fmp4_muxed fmp4_av1_opus "${tiny_src[@]}" -c:v libaom-av1 -cpu-used 8 -g 25 -b:v 100k -c:a libopus -b:a 48k
fmp4_muxed fmp4_vp9_flac "${tiny_src[@]}" -c:v libvpx-vp9 -deadline realtime -g 25 -b:v 100k -c:a flac
fmp4_muxed fmp4_alac "${tiny_src[@]}" -c:v libx264 -preset veryfast -g 25 -b:v 100k -c:a alac
# 编码参数相同、解码配置不同：H.264 的 High（fmp4_alac）与 Baseline；立体声 AAC 的 LC 与 HE-AAC（解码都是 48 kHz
# 双声道，ADTS 帧头不同）。HE-AAC 用 macOS 的 AudioToolbox 编码器（aac_at）编
fmp4_muxed fmp4_baseline "${tiny_src[@]}" -c:v libx264 -preset veryfast -profile:v baseline -g 25 -b:v 100k "${aac[@]}"
ts_segments ts_aac_stereo "${one_src[@]}" "${h264[@]}" -c:a aac -ac 2 -b:a 64k
ts_segments ts_he_aac "${one_src[@]}" "${h264[@]}" -c:a aac_at -profile:a 4 -ac 2 -b:a 48k
# 纯音频 fMP4：AudioToolbox 编的 LC 单声道（AudioSpecificConfig 省略「没有 SBR」，与 fmp4_a 的等价）、FFmpeg 编的 LC
# 双声道与 AudioToolbox 编的 HE-AAC 双声道（解码都是 48 kHz 双声道，profile 不同）；E-AC-3
read -r -a tone_src <<< "-f lavfi -i sine=frequency=440:sample_rate=48000 -t 2"
fmp4_muxed fmp4_aac_at "${tone_src[@]}" -c:a aac_at -ac 1 -b:a 64k
fmp4_muxed fmp4_aac_stereo "${tone_src[@]}" -c:a aac -ac 2 -b:a 64k
fmp4_muxed fmp4_eac3 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 -c:a eac3 -b:a 96k
fmp4_muxed fmp4_he_aac "${tone_src[@]}" -c:a aac_at -profile:a 4 -ac 2 -b:a 48k

# 打包音频（RFC 8216 3.4）：约 3 秒正弦音的裸音频帧按 1 秒切成 3 片，不带 ID3 标签，测试按要的时间戳加上。$1 目录名，
# $2 扩展名，其余为编码与切分参数
packed() {
  local name=$1 ext=$2
  shift 2
  rm -rf -- "${DIR:?}/packed/$name"
  mkdir -p "$DIR/packed/$name"
  "${ff[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000 -t 2.95 "$@" \
    -f segment -segment_time 1 "$DIR/packed/$name/seg%d.$ext"
}
packed aac aac "${aac[@]}" -segment_format adts
packed ac3 ac3 -c:a ac3 -ac 6 -b:a 384k -segment_format ac3
packed eac3 ec3 -c:a eac3 -ac 6 -b:a 384k -segment_format eac3
packed mp3 mp3 -c:a libmp3lame -b:a 64k -segment_format mp3 -segment_format_options id3v2_version=0:write_xing=0
# 每片开头带 Info 帧（MP3 封装器默认写出，不含音频）
packed mp3_info mp3 -c:a libmp3lame -b:a 64k -segment_format mp3 -segment_format_options id3v2_version=0

# 直播录制：4 秒、时间戳连续的节目，用于逐段放出、窗口滑动与缺失的分片
read -r -a long_src <<< "$(source_args testsrc2 160x90 440 4)"
ts_segments ts_long "${long_src[@]}" "${h264[@]}" "${aac[@]}"

# 按固定字节数（不按帧）切成 4 片的 TS：音频 PES 跨在分片边界上，去掉一片后缺片处的 PES 不完整
rm -rf -- "${DIR:?}/ts_cut"
mkdir -p "$DIR/ts_cut"
"${ff[@]}" $(source_args testsrc2 160x90 440 4) "${h264[@]}" "${aac[@]}" -f mpegts "$TMP/cut.ts"
cut_packets=$(( ($(wc -c < "$TMP/cut.ts") / 188 + 3) / 4 ))
for i in 0 1 2 3; do
  dd if="$TMP/cut.ts" of="$DIR/ts_cut/seg$i.ts" bs=188 skip=$((i * cut_packets)) count="$cut_packets" 2>/dev/null
done

# 边界重复一帧：两个 10 帧/秒、没有 B 帧的纯视频分片，第二个从第一个的最后一帧开始，两帧的解码时间戳相同
rm -rf -- "${DIR:?}/ts_repeat"
mkdir -p "$DIR/ts_repeat"
repeat=(-f lavfi -i testsrc2=size=160x90:rate=10)
repeat_enc=(-c:v libx264 -preset veryfast -bf 0 -g 10 -an -f mpegts)
"${ff[@]}" "${repeat[@]}" -t 1 "${repeat_enc[@]}" "$DIR/ts_repeat/seg0.ts"
"${ff[@]}" "${repeat[@]}" -ss 0.9 -t 1 -output_ts_offset 0.9 "${repeat_enc[@]}" "$DIR/ts_repeat/seg1.ts"

# 帧稀疏的纯视频：两个各只有一帧的分片，第二帧晚 1.95 秒（调用方把两片都声明为 1 秒：一帧在第一片开头、一帧在第二片
# 末尾，相邻两帧隔了将近两片，内容仍连续）
rm -rf -- "${DIR:?}/ts_sparse"
mkdir -p "$DIR/ts_sparse"
"${ff[@]}" "${repeat[@]}" -frames:v 1 "${repeat_enc[@]}" "$DIR/ts_sparse/seg0.ts"
"${ff[@]}" "${repeat[@]}" -frames:v 1 -output_ts_offset 1.95 "${repeat_enc[@]}" "$DIR/ts_sparse/seg1.ts"

# E-AC-3 每帧 3 块（码率高于 1.024 Mbps 时 FFmpeg 的编码器这样编），合并应报放不进 MP4
rm -rf -- "${DIR:?}/ts_eac3_short"
mkdir -p "$DIR/ts_eac3_short"
"${ff[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000 -t 0.5 -ac 6 -c:a eac3 -b:a 1500k -f mpegts \
  "$DIR/ts_eac3_short/seg0.ts"

# 组内换参数：两个时间戳相接（第二个晚 0.1 秒开始）、没有 B 帧的分片，第二个的分辨率与采样率都不同
rm -rf -- "${DIR:?}/ts_param_change"
mkdir -p "$DIR/ts_param_change"
change_enc=(-c:v libx264 -preset veryfast -bf 0 -g 10 -b:v 150k "${aac[@]}" -f mpegts)
"${ff[@]}" -f lavfi -i testsrc2=size=320x180:rate=10 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 \
  "${change_enc[@]}" "$DIR/ts_param_change/seg0.ts"
"${ff[@]}" -f lavfi -i testsrc2=size=160x90:rate=10 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 1 \
  -output_ts_offset 1.1 "${change_enc[@]}" "$DIR/ts_param_change/seg1.ts"

# H.264 开放 GOP、去掉 SEI（没有 recovery point）：4 秒按 1 秒切成 4 片，第二片起以非 IDR 的 I 帧开头，FFmpeg 不给它打
# 关键帧标志、之后的帧参考它之前的帧；每帧都带参数集
read -r -a four_src <<< "$(source_args testsrc2 320x180 440 4)"
ts_segments ts_h264_open_gop "${four_src[@]}" -c:v libx264 -preset veryfast -x264-params open-gop=1:ref=3:keyint=25:scenecut=0 \
  -pix_fmt yuv420p -b:v 150k -bsf:v filter_units=remove_types=6,dump_extra=freq=all "${aac[@]}"
# HEVC 闭合 GOP 带 RADL：2 秒按 1 秒切成两片，第二片以 IDR_W_RADL 开头，紧跟两帧解得出的前导帧（RADL）
ts_segments ts_hevc_radl -f lavfi -i testsrc2=size=320x180:rate=25 -t 2 -c:v libx265 -preset veryfast \
  -x265-params log-level=error:open-gop=0:bframes=3:radl=2:keyint=25:min-keyint=25:scenecut=0 -pix_fmt yuv420p -b:v 150k -an
# 长 GOP（只有开头一个 IDR）、每帧都带参数集的 H.264 按字节切成两半：后一半参数探测得出，却没有能开始解码的帧
rm -rf -- "${DIR:?}/ts_long_gop"
mkdir -p "$DIR/ts_long_gop"
"${ff[@]}" -f lavfi -i testsrc2=size=160x90:rate=25 -t 4 -c:v libx264 -preset veryfast -x264-params keyint=250:scenecut=0 \
  -flags:v +global_header -pix_fmt yuv420p -b:v 100k -bsf:v dump_extra=freq=all -an -f mpegts "$TMP/long_gop.ts"
half=$(( ($(wc -c < "$TMP/long_gop.ts") / 188 + 1) / 2 ))
dd if="$TMP/long_gop.ts" of="$DIR/ts_long_gop/seg0.ts" bs=188 count="$half" 2>/dev/null
dd if="$TMP/long_gop.ts" of="$DIR/ts_long_gop/seg1.ts" bs=188 skip="$half" 2>/dev/null

# 组内时间戳往前跳（来源在时间戳重新开始处漏标 EXT-X-DISCONTINUITY）：两个各 1 秒的分片，第二个晚 1000 秒开始
rm -rf -- "${DIR:?}/ts_jump"
mkdir -p "$DIR/ts_jump"
"${ff[@]}" -f lavfi -i testsrc2=size=320x180:rate=10 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 \
  "${change_enc[@]}" "$DIR/ts_jump/seg0.ts"
"${ff[@]}" -f lavfi -i testsrc2=size=320x180:rate=10 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 \
  -output_ts_offset 1001 "${change_enc[@]}" "$DIR/ts_jump/seg1.ts"

# 组内换音频 PID：两个时间戳相接的分片，第二个的音频 PID 从 0x101 换成 0x102
rm -rf -- "${DIR:?}/ts_pid_change"
mkdir -p "$DIR/ts_pid_change"
pid_src=(-f lavfi -i testsrc2=size=320x180:rate=10 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1)
"${ff[@]}" "${pid_src[@]}" "${change_enc[@]}" "$DIR/ts_pid_change/seg0.ts"
"${ff[@]}" "${pid_src[@]}" -output_ts_offset 1.1 -streamid 1:0x102 "${change_enc[@]}" "$DIR/ts_pid_change/seg1.ts"

# 一开始就有两路音频（如双语）：取第一路，另一路不进输出，不算换了 PID
rm -rf -- "${DIR:?}/ts_two_audio"
mkdir -p "$DIR/ts_two_audio"
"${ff[@]}" -f lavfi -i testsrc2=size=320x180:rate=25 -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -f lavfi -i sine=frequency=660:sample_rate=48000 -t 1 -map 0:v -map 1:a -map 2:a "${h264[@]}" "${aac[@]}" \
  -f mpegts "$DIR/ts_two_audio/seg0.ts"

# 组内换色度采样：两个时间戳相接、宽高相同的纯视频分片，第二个为 4:4:4
rm -rf -- "${DIR:?}/ts_chroma_change"
mkdir -p "$DIR/ts_chroma_change"
chroma=(-f lavfi -i testsrc2=size=320x180:rate=10 -t 1)
chroma_enc=(-c:v libx264 -preset veryfast -bf 0 -g 10 -b:v 150k -an -f mpegts)
"${ff[@]}" "${chroma[@]}" -pix_fmt yuv420p "${chroma_enc[@]}" "$DIR/ts_chroma_change/seg0.ts"
"${ff[@]}" "${chroma[@]}" -output_ts_offset 1.1 -pix_fmt yuv444p "${chroma_enc[@]}" "$DIR/ts_chroma_change/seg1.ts"

# 回绕点前：一个纯视频分片，第一个时间戳比 33 位回绕点前 60 秒早 0.05 秒（mpegts 封装器另加 1.4 秒的起始延迟）
rm -rf -- "${DIR:?}/ts_wrap"
mkdir -p "$DIR/ts_wrap"
"${ff[@]}" "${repeat[@]}" -t 1 -output_ts_offset 95382.26768 "${repeat_enc[@]}" "$DIR/ts_wrap/seg0.ts"
# 回绕点前 60 秒之后：一个纯音频分片，第一个时间戳比那条界线晚约 0.03 秒，与 ts_wrap 跨在界线两侧
rm -rf -- "${DIR:?}/ts_wrap_audio"
mkdir -p "$DIR/ts_wrap_audio"
"${ff[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 "${aac[@]}" -output_ts_offset 95382.36768 \
  -f mpegts "$DIR/ts_wrap_audio/seg0.ts"

# 合并完整文件（hs_m3u8_remux::merge_files）用的 2 秒完整文件，放在 files 下：
# - video_h264_frag.mp4：YouTube 那样 ftyp、moov、sidx 与各 moof/mdat 连在一个文件里的分段 MP4，H.264 带 B 帧
# - audio_aac.m4a：普通 M4A（编辑列表跳过编码器的起始延迟）；video_vp9.webm 等按名称为编码与容器
# - audio_aac.mkv：Matroska 里 48 kHz 的 AAC，时间戳只精确到毫秒，一帧 21.333 毫秒
# - audio_eac3_short.mkv：每帧 3 块的 E-AC-3（码率高于 1.024 Mbps 时 FFmpeg 的编码器这样编），放不进 MP4
# - av_h264_ac3.mkv：同一文件里有带 B 帧的 H.264 与 AC-3（Matroska 只存 PTS，DTS 要由 FFmpeg 推出）
# - av_h264_aac.ts：TS 的时间戳从 1.4 秒（mpegts 封装器的起始延迟）开始，与从 0 开始的文件合并时各自平移
# - audio.aac、audio.mp3：裸 ADTS 与带 ID3v2、Info 帧的 MP3；audio.ac3：裸 AC-3，合并不收
rm -rf -- "${DIR:?}/files"
mkdir -p "$DIR/files"
files_video=(-f lavfi -i testsrc2=size=160x90:rate=25 -t 2)
files_audio=(-f lavfi -i sine=frequency=440:sample_rate=48000 -t 2)
files_h264=("${h264[@]}" -bf 2 -b:v 80k)
"${ff[@]}" "${files_video[@]}" "${files_h264[@]}" \
  -movflags +frag_keyframe+empty_moov+default_base_moof+global_sidx+skip_trailer -f mp4 "$DIR/files/video_h264_frag.mp4"
"${ff[@]}" "${files_audio[@]}" "${aac[@]}" "$DIR/files/audio_aac.m4a"
"${ff[@]}" "${files_video[@]}" -c:v libvpx-vp9 -deadline realtime -g 25 -b:v 80k "$DIR/files/video_vp9.webm"
"${ff[@]}" "${files_video[@]}" -c:v libaom-av1 -cpu-used 8 -g 25 -b:v 80k "$DIR/files/video_av1.webm"
"${ff[@]}" "${files_audio[@]}" -c:a libopus -b:a 32k "$DIR/files/audio_opus.webm"
"${ff[@]}" "${files_audio[@]}" -c:a libvorbis -b:a 48k "$DIR/files/audio_vorbis.webm"
"${ff[@]}" "${files_audio[@]}" -c:a flac "$DIR/files/audio_flac.mkv"
"${ff[@]}" "${files_audio[@]}" -c:a eac3 -ac 6 -b:a 384k "$DIR/files/audio_eac3.mkv"
"${ff[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000 -t 0.5 -ac 6 -c:a eac3 -b:a 1500k "$DIR/files/audio_eac3_short.mkv"
"${ff[@]}" "${files_audio[@]}" "${aac[@]}" "$DIR/files/audio_aac.mkv"
"${ff[@]}" "${files_video[@]}" "${files_audio[@]}" "${files_h264[@]}" -c:a ac3 -b:a 96k "$DIR/files/av_h264_ac3.mkv"
"${ff[@]}" "${files_video[@]}" "${files_audio[@]}" "${files_h264[@]}" "${aac[@]}" -f mpegts "$DIR/files/av_h264_aac.ts"
"${ff[@]}" "${files_audio[@]}" "${aac[@]}" -f adts "$DIR/files/audio.aac"
"${ff[@]}" "${files_audio[@]}" -c:a libmp3lame -b:a 64k "$DIR/files/audio.mp3"
"${ff[@]}" "${files_audio[@]}" -c:a ac3 -b:a 96k -f ac3 "$DIR/files/audio.ac3"

find "$DIR" -type f ! -name generate.sh | sort | xargs ls -l
